//! [`Service`]: bounded, singleflight-coalesced, cached, per-site-limited
//! server-side link preview service.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use noxa_netproto::{LinkPreviewRequest, LinkPreviewResult};
use tokio::sync::{Semaphore, watch};
use url::Url;

use crate::html_extract::public_page_preview;
use crate::providers::{
    fetch_video_portal_preview, fetch_x_post_preview, fetch_youtube_preview,
    portal_preview_redirect,
};
use crate::raster::raster;
use crate::transport::{
    HttpRequest, HttpResponse, RedirectDecision, SafeHttpsTransport, Transport,
    execute_with_redirects,
};
use crate::url_guard::{limit_preview_text, page_url, parse_media_type, site_key, site_of};
use crate::{
    CACHE_TTL, Error, MAX_CACHE_ENTRIES, MAX_HTML_BYTES, MAX_IMAGE_BYTES, MAX_PROVIDER_BYTES,
    MAX_REDIRECTS, MAX_SLOTS, MAX_URL_BYTES, PREVIEW_TIMEOUT, USER_AGENT,
};

type CacheKey = (String, String);

struct CacheEntry {
    result: LinkPreviewResult,
    expires: Instant,
}

type InflightResult = Result<LinkPreviewResult, Error>;

struct ServiceState {
    cache: HashMap<CacheKey, CacheEntry>,
    inflight: HashMap<CacheKey, watch::Receiver<Option<InflightResult>>>,
    hosts: HashSet<String>,
}

struct ServiceInner {
    state: Mutex<ServiceState>,
    slots: Arc<Semaphore>,
    transport: Arc<dyn Transport>,
}

/// Server-side link preview service with caching, in-flight coalescing,
/// global concurrency capping (8 slots), and per-site exclusivity.
#[derive(Clone)]
pub struct Service {
    inner: Arc<ServiceInner>,
}

impl Default for Service {
    fn default() -> Self {
        Self::new()
    }
}

impl Service {
    /// Creates a new link preview service using the safe HTTPS transport.
    #[must_use]
    pub fn new() -> Self {
        Self::with_transport(Arc::new(SafeHttpsTransport::new()))
    }

    /// Creates a new link preview service backed by a custom [`Transport`]
    /// (for deterministic testing and golden verification).
    #[must_use]
    pub fn with_transport(transport: Arc<dyn Transport>) -> Self {
        Self {
            inner: Arc::new(ServiceInner {
                state: Mutex::new(ServiceState {
                    cache: HashMap::new(),
                    inflight: HashMap::new(),
                    hosts: HashSet::new(),
                }),
                slots: Arc::new(Semaphore::new(MAX_SLOTS)),
                transport,
            }),
        }
    }

    /// Returns the number of currently held sites (useful for leak assertions
    /// in tests).
    #[must_use]
    pub fn held_sites_count(&self) -> usize {
        self.inner.state.lock().expect("state lock").hosts.len()
    }

    /// Acquires all global concurrency slots (for testing saturation).
    #[doc(hidden)]
    pub fn try_acquire_slot(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        Arc::clone(&self.inner.slots).try_acquire_owned().ok()
    }

    /// Fetches or returns a cached link preview for `req`.
    ///
    /// Dropping the returned future cancels waiting for this caller without
    /// aborting a shared in-flight fetch or leaking site holds / slot permits
    /// (matching Go's `context.WithoutCancel`).
    pub async fn preview(&self, req: LinkPreviewRequest) -> Result<LinkPreviewResult, Error> {
        if req.resource.len() > MAX_URL_BYTES || req.provider.len() > MAX_PROVIDER_BYTES {
            return Err(Error::Unavailable);
        }

        enum Lookup {
            Cached(LinkPreviewResult),
            Wait(watch::Receiver<Option<InflightResult>>),
            Start(
                watch::Sender<Option<InflightResult>>,
                watch::Receiver<Option<InflightResult>>,
            ),
        }

        let key: CacheKey = (req.provider.clone(), req.resource.clone());
        let lookup = {
            let mut state = self.inner.state.lock().expect("state lock");
            if let Some(entry) = state.cache.get(&key)
                && Instant::now() < entry.expires
            {
                Lookup::Cached(entry.result.clone())
            } else if let Some(existing_rx) = state.inflight.get(&key) {
                Lookup::Wait(existing_rx.clone())
            } else {
                let (tx, rx) = watch::channel(None);
                state.inflight.insert(key.clone(), rx.clone());
                Lookup::Start(tx, rx)
            }
        };
        let (tx, mut rx) = match lookup {
            Lookup::Cached(result) => return Ok(result),
            Lookup::Wait(mut wait_rx) => return await_inflight(&mut wait_rx).await,
            Lookup::Start(tx, rx) => (tx, rx),
        };

        // Acquire site hold and global slot synchronously before spawning so
        // immediate rejections never wait on the runtime scheduler.
        let hold = match site_key(&req) {
            site if !site.is_empty() => {
                if !self.inner.admit_site(&site) {
                    self.inner
                        .finish_inflight(&key, &tx, Err(Error::Unavailable));
                    return Err(Error::Unavailable);
                }
                Some(Arc::new(SiteHold::new(Arc::clone(&self.inner), site)))
            }
            _ => None,
        };

        let Ok(permit) = Arc::clone(&self.inner.slots).try_acquire_owned() else {
            drop(hold);
            self.inner
                .finish_inflight(&key, &tx, Err(Error::Unavailable));
            return Err(Error::Unavailable);
        };

        // Spawn the bounded fetch so cancelling a single caller does not leak
        // permits/sites or abort coalesced waiters.
        let inner = Arc::clone(&self.inner);
        tokio::spawn(async move {
            struct InflightGuard {
                inner: Arc<ServiceInner>,
                key: CacheKey,
                tx: Option<watch::Sender<Option<InflightResult>>>,
            }
            impl InflightGuard {
                fn complete(mut self, outcome: InflightResult) {
                    if let Some(tx) = self.tx.take() {
                        self.inner.finish_inflight(&self.key, &tx, outcome);
                    }
                }
            }
            impl Drop for InflightGuard {
                fn drop(&mut self) {
                    if let Some(tx) = self.tx.take() {
                        self.inner
                            .finish_inflight(&self.key, &tx, Err(Error::Unavailable));
                    }
                }
            }

            let guard = InflightGuard {
                inner: Arc::clone(&inner),
                key: key.clone(),
                tx: Some(tx),
            };
            let outcome = match tokio::time::timeout(
                PREVIEW_TIMEOUT,
                inner.fetch(&req, hold.clone()),
            )
            .await
            {
                Ok(Ok(result)) => {
                    {
                        let mut state = inner.state.lock().expect("state lock");
                        if state.cache.len() >= MAX_CACHE_ENTRIES
                            && let Some(evict) = state.cache.keys().next().cloned()
                        {
                            state.cache.remove(&evict);
                        }
                        state.cache.insert(
                            key.clone(),
                            CacheEntry {
                                result: result.clone(),
                                expires: Instant::now() + CACHE_TTL,
                            },
                        );
                    }
                    Ok(result)
                }
                Ok(Err(_)) | Err(_) => Err(Error::Unavailable),
            };
            // Drop site hold and slot permit BEFORE waking waiters so an
            // immediate back-to-back request for the same site does not race.
            drop(hold);
            drop(permit);
            guard.complete(outcome);
        });

        await_inflight(&mut rx).await
    }
}

async fn await_inflight(
    rx: &mut watch::Receiver<Option<InflightResult>>,
) -> Result<LinkPreviewResult, Error> {
    loop {
        if let Some(res) = rx.borrow().as_ref() {
            return match res {
                Ok(val) => Ok(val.clone()),
                Err(_) => Err(Error::Unavailable),
            };
        }
        if rx.changed().await.is_err() {
            return Err(Error::Unavailable);
        }
    }
}

struct SiteHold {
    inner: Arc<ServiceInner>,
    sites: Mutex<Vec<String>>,
}

impl SiteHold {
    fn new(inner: Arc<ServiceInner>, initial: String) -> Self {
        Self {
            inner,
            sites: Mutex::new(vec![initial]),
        }
    }

    fn admit(&self, url: &Url) -> Result<(), Error> {
        let site = site_of(url);
        let mut sites = self.sites.lock().expect("sites lock");
        if sites.iter().any(|s| s == &site) {
            return Ok(());
        }
        if !self.inner.admit_site(&site) {
            return Err(Error::Unavailable);
        }
        sites.push(site);
        Ok(())
    }
}

impl Drop for SiteHold {
    fn drop(&mut self) {
        let sites = self.sites.lock().expect("sites lock");
        let mut state = self.inner.state.lock().expect("state lock");
        for site in sites.iter() {
            state.hosts.remove(site);
        }
    }
}

impl ServiceInner {
    fn admit_site(&self, site: &str) -> bool {
        let mut state = self.state.lock().expect("state lock");
        if state.hosts.contains(site) {
            return false;
        }
        state.hosts.insert(site.to_owned());
        true
    }

    fn finish_inflight(
        &self,
        key: &CacheKey,
        tx: &watch::Sender<Option<InflightResult>>,
        result: InflightResult,
    ) {
        {
            let mut state = self.state.lock().expect("state lock");
            state.inflight.remove(key);
        }
        let _ = tx.send(Some(result));
    }

    async fn fetch(
        self: &Arc<Self>,
        req: &LinkPreviewRequest,
        hold: Option<Arc<SiteHold>>,
    ) -> Result<LinkPreviewResult, Error> {
        let mut result = LinkPreviewResult::default();
        let mut thumbnail = String::new();
        let provider = req.provider.clone();

        match req.provider.as_str() {
            "image" => {
                result.thumbnail = self.fetch_image(&req.resource, hold.as_deref()).await?;
                return Ok(result);
            }
            "youtube" => {
                let inner = Arc::clone(self);
                let p = fetch_youtube_preview(&req.resource, move |http_req| {
                    let inner = Arc::clone(&inner);
                    let prov = provider.clone();
                    Box::pin(async move { inner.metadata_request(http_req, &prov, None).await })
                })
                .await?;
                result.title = p.title;
                result.author = p.author;
                thumbnail = format!("https://i.ytimg.com/vi/{}/hqdefault.jpg", req.resource);
            }
            "x" => {
                let inner = Arc::clone(self);
                let p = fetch_x_post_preview(&req.resource, move |http_req| {
                    let inner = Arc::clone(&inner);
                    let prov = provider.clone();
                    Box::pin(async move { inner.metadata_request(http_req, &prov, None).await })
                })
                .await?;
                result.author = p.author;
                result.text = p.text;
            }
            "web" => {
                let u = page_url(&req.resource)?;
                let mut http_req = HttpRequest::get(u);
                http_req.max_body_bytes = MAX_HTML_BYTES;
                let resp = self
                    .metadata_request(http_req, "web", hold.as_deref())
                    .await?;
                if resp.status != 200 || resp.body.len() > MAX_HTML_BYTES {
                    return Err(Error::Unavailable);
                }
                let p = public_page_preview(&resp.body);
                result.title = limit_preview_text(&p.title, 200);
                result.author = limit_preview_text(&p.author, 120);
                result.description = limit_preview_text(&p.description, 200);
                if !p.thumbnail.is_empty()
                    && let Ok(resolved) = resp.final_url.join(&p.thumbnail)
                {
                    thumbnail = resolved.into();
                }
            }
            _ => {
                let inner = Arc::clone(self);
                let p = fetch_video_portal_preview(&req.provider, &req.resource, move |http_req| {
                    let inner = Arc::clone(&inner);
                    let prov = provider.clone();
                    Box::pin(async move { inner.metadata_request(http_req, &prov, None).await })
                })
                .await?;
                result.title = p.title;
                result.author = p.author;
                result.description = p.description;
                result.live_state = p.live_state;
                result.category = p.category;
                result.starts_at = p.starts_at;
                thumbnail = p.thumbnail;
            }
        }

        if !thumbnail.is_empty()
            && let Ok(data) = self.fetch_image(&thumbnail, hold.as_deref()).await
        {
            result.thumbnail = data;
        }
        Ok(result)
    }

    async fn metadata_request(
        &self,
        mut req: HttpRequest,
        provider: &str,
        hold: Option<&SiteHold>,
    ) -> Result<HttpResponse, Error> {
        page_url(req.url.as_str())?;
        req.user_agent = Some(USER_AGENT.to_owned());

        let is_web_or_image = provider == "web" || provider == "image";
        let resp = execute_with_redirects(self.transport.as_ref(), req, |raw_target, via| {
            if is_web_or_image {
                check_web_redirect(raw_target, via.len(), hold)
            } else {
                if page_url(raw_target).is_err() {
                    return RedirectDecision::Reject(Error::Unavailable);
                }
                portal_preview_redirect(provider, raw_target, via.len())
            }
        })
        .await?;

        let kind = resp
            .content_type
            .as_deref()
            .and_then(parse_media_type)
            .unwrap_or_default();
        if !matches!(
            kind.as_str(),
            "text/html" | "application/json" | "application/ld+json"
        ) {
            return Err(Error::Unavailable);
        }
        Ok(resp)
    }

    async fn fetch_image(&self, value: &str, hold: Option<&SiteHold>) -> Result<String, Error> {
        let u = page_url(value)?;
        if let Some(h) = hold {
            h.admit(&u)?;
        }
        let mut req = HttpRequest::get(u);
        req.max_body_bytes = MAX_IMAGE_BYTES;

        let resp = execute_with_redirects(self.transport.as_ref(), req, |raw_target, via| {
            check_web_redirect(raw_target, via.len(), hold)
        })
        .await?;

        let kind = resp
            .content_type
            .as_deref()
            .and_then(parse_media_type)
            .unwrap_or_default();
        if resp.status != 200
            || !matches!(
                kind.as_str(),
                "image/jpeg" | "image/png" | "image/gif" | "image/webp"
            )
        {
            return Err(Error::Unavailable);
        }
        if resp.body.len() > MAX_IMAGE_BYTES {
            return Err(Error::Unavailable);
        }
        let body = resp.body;
        tokio::task::spawn_blocking(move || raster(&body))
            .await
            .map_err(|_| Error::Unavailable)?
    }
}

fn check_web_redirect(
    raw_target: &str,
    via_len: usize,
    hold: Option<&SiteHold>,
) -> RedirectDecision {
    if via_len >= MAX_REDIRECTS {
        return RedirectDecision::Reject(Error::Unavailable);
    }
    let next = match page_url(raw_target) {
        Ok(u) => u,
        Err(err) => return RedirectDecision::Reject(err),
    };
    if let Some(h) = hold
        && let Err(err) = h.admit(&next)
    {
        return RedirectDecision::Reject(err);
    }
    RedirectDecision::Follow(next)
}
