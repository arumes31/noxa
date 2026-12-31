//! Windows notifications with buttons and an answer field
//! (port of `client/internal/wintoast`).

use std::sync::{Arc, Mutex};

use noxa_client::desktop::{
    ToastActivationCallback, ToastBackend, WinToast, WinToastAppData, WinToastError,
};

type SharedCallback = Arc<Mutex<Option<ToastActivationCallback>>>;

/// Native Windows [`ToastBackend`].
#[derive(Default)]
pub struct Win32ToastBackend {
    callback: SharedCallback,
    #[cfg(target_os = "windows")]
    worker: Mutex<Option<win32_impl::Worker>>,
}

impl Win32ToastBackend {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[cfg(target_os = "windows")]
impl Win32ToastBackend {
    fn run(
        &self,
        call: impl FnOnce() -> windows::core::Result<()> + Send + 'static,
    ) -> Result<(), WinToastError> {
        self.worker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .ok_or(WinToastError::NotRegistered)?
            .run(call)
    }
}

#[cfg(target_os = "windows")]
impl ToastBackend for Win32ToastBackend {
    fn set_callback(&self, cb: Option<ToastActivationCallback>) {
        *self.callback.lock().unwrap_or_else(|e| e.into_inner()) = cb;
    }

    fn register(&self, data: &WinToastAppData) -> Result<(), WinToastError> {
        let plan = noxa_client::desktop::plan_wintoast_registration(data)?;
        let write = |key: &str, name: &str, value: &str| {
            crate::system::write_user_string(key, name, value).map_err(WinToastError::Platform)
        };
        for (name, value) in &plan.app_values {
            write(&plan.app_key, name, value)?;
        }
        write(&plan.server_key, "", &plan.server_value)?;
        let mut worker = self.worker.lock().unwrap_or_else(|e| e.into_inner());
        if worker.is_none() {
            *worker = Some(win32_impl::Worker::start(
                &plan.clsid_normalized,
                Arc::clone(&self.callback),
            )?);
        }
        Ok(())
    }

    fn show(&self, app_id: &str, toast: &WinToast) -> Result<(), WinToastError> {
        let (app_id, toast) = (app_id.to_owned(), toast.clone());
        self.run(move || win32_impl::show(&app_id, &toast))
    }

    fn remove(&self, app_id: &str, group: &str, tag: &str) -> Result<(), WinToastError> {
        let (app_id, group, tag) = (app_id.into(), group.into(), tag.into());
        self.run(move || {
            win32_impl::Manager::History()?.RemoveGroupedTagWithId(&tag, &group, &app_id)
        })
    }

    fn clear(&self, app_id: &str) -> Result<(), WinToastError> {
        let app_id = app_id.into();
        self.run(move || win32_impl::Manager::History()?.ClearWithId(&app_id))
    }
}

#[cfg(not(target_os = "windows"))]
impl ToastBackend for Win32ToastBackend {
    fn set_callback(&self, cb: Option<ToastActivationCallback>) {
        *self.callback.lock().unwrap_or_else(|e| e.into_inner()) = cb;
    }

    fn register(&self, _: &WinToastAppData) -> Result<(), WinToastError> {
        Err(WinToastError::Unsupported)
    }

    fn show(&self, _: &str, _: &WinToast) -> Result<(), WinToastError> {
        Err(WinToastError::Unsupported)
    }

    fn remove(&self, _: &str, _: &str, _: &str) -> Result<(), WinToastError> {
        Err(WinToastError::Unsupported)
    }

    fn clear(&self, _: &str) -> Result<(), WinToastError> {
        Err(WinToastError::Unsupported)
    }
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod win32_impl {
    use std::ffi::c_void;
    use std::sync::{PoisonError, mpsc};

    use noxa_client::desktop::{WINTOAST_MAX_USER_INPUTS, WinToastUserData};
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::UI::Notifications::ToastNotification;
    pub(super) use windows::UI::Notifications::ToastNotificationManager as Manager;
    use windows::Win32::Foundation::{CLASS_E_NOAGGREGATION, E_POINTER};
    use windows::Win32::System::Com::{
        CLSCTX_LOCAL_SERVER, COINIT_MULTITHREADED, CoInitializeEx, CoRegisterClassObject,
        CoRevokeClassObject, CoUninitialize, IClassFactory, IClassFactory_Impl, REGCLS_MULTIPLEUSE,
    };
    use windows::Win32::UI::Notifications::{
        INotificationActivationCallback, INotificationActivationCallback_Impl,
        NOTIFICATION_USER_INPUT_DATA,
    };
    use windows::core::{BOOL, GUID, HSTRING, IUnknown, Interface, PCWSTR, Ref, implement};

    use super::{SharedCallback, WinToast, WinToastError};

    /// Windows calls this when the user clicks a notification or a button.
    #[implement(INotificationActivationCallback)]
    struct Activator(SharedCallback);

    impl INotificationActivationCallback_Impl for Activator_Impl {
        fn Activate(
            &self,
            app_id: &PCWSTR,
            arguments: &PCWSTR,
            data: *const NOTIFICATION_USER_INPUT_DATA,
            count: u32,
        ) -> windows::core::Result<()> {
            // SAFETY: Windows passes NUL-terminated strings and `count` input
            // entries, all valid until this call returns; they are copied here.
            let (app_id, arguments, inputs) = unsafe {
                let raw = if data.is_null() {
                    &[]
                } else {
                    std::slice::from_raw_parts(data, (count as usize).min(WINTOAST_MAX_USER_INPUTS))
                };
                let inputs: Vec<_> = raw
                    .iter()
                    .map(|item| WinToastUserData {
                        key: text(&item.Key),
                        value: text(&item.Value),
                    })
                    .collect();
                (text(app_id), text(arguments), inputs)
            };
            let callback = self
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            if let Some(callback) = callback {
                callback(&app_id, &arguments, &inputs);
            }
            Ok(())
        }
    }

    /// # Safety
    /// `value` is null or a NUL-terminated string that is valid for the call.
    unsafe fn text(value: &PCWSTR) -> String {
        if value.is_null() {
            return String::new();
        }
        // SAFETY: See above.
        String::from_utf16_lossy(unsafe { value.as_wide() })
    }

    #[implement(IClassFactory)]
    struct Factory(INotificationActivationCallback);

    impl IClassFactory_Impl for Factory_Impl {
        fn CreateInstance(
            &self,
            outer: Ref<IUnknown>,
            iid: *const GUID,
            object: *mut *mut c_void,
        ) -> windows::core::Result<()> {
            if object.is_null() || iid.is_null() {
                return Err(E_POINTER.into());
            }
            if !outer.is_null() {
                // SAFETY: `object` was checked above.
                unsafe { *object = std::ptr::null_mut() };
                return Err(CLASS_E_NOAGGREGATION.into());
            }
            // SAFETY: COM passes a readable interface id and a writable result.
            unsafe { self.0.query(iid, object) }.ok()
        }

        fn LockServer(&self, _: BOOL) -> windows::core::Result<()> {
            Ok(())
        }
    }

    fn platform(stage: &str) -> impl Fn(windows::core::Error) -> WinToastError {
        move |e| WinToastError::Platform(format!("{stage}: {}", e.message()))
    }

    type Call = Box<dyn FnOnce() + Send>;

    /// One thread in the multithreaded apartment for every notification call.
    /// It also answers for the activator class.
    pub(super) struct Worker(mpsc::Sender<Call>);

    impl Worker {
        pub(super) fn start(clsid: &str, callback: SharedCallback) -> Result<Self, WinToastError> {
            let clsid = GUID::try_from(clsid.trim_matches(['{', '}']))
                .map_err(platform("activator class"))?;
            let (tx, calls) = mpsc::channel::<Call>();
            let (ready, started) = mpsc::sync_channel(1);
            std::thread::Builder::new()
                .name("noxa-notifications".to_owned())
                .spawn(move || {
                    // SAFETY: Plain per-thread initialization of a new thread.
                    if let Err(e) = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok() {
                        let _ = ready.send(Err(platform("COM")(e)));
                        return;
                    }
                    {
                        let factory: IClassFactory = Factory(Activator(callback).into()).into();
                        // SAFETY: COM keeps its own reference to the factory.
                        let cookie = unsafe {
                            CoRegisterClassObject(
                                &clsid,
                                &factory,
                                CLSCTX_LOCAL_SERVER,
                                REGCLS_MULTIPLEUSE,
                            )
                        };
                        match cookie {
                            Ok(cookie) => {
                                let _ = ready.send(Ok(()));
                                for call in calls {
                                    call();
                                }
                                // SAFETY: Ends exactly the registration above.
                                let _ = unsafe { CoRevokeClassObject(cookie) };
                            }
                            Err(e) => {
                                let _ = ready.send(Err(platform("activator")(e)));
                            }
                        }
                    }
                    // SAFETY: Balances the initialization; no COM pointer is left.
                    unsafe { CoUninitialize() };
                })
                .map_err(|e| WinToastError::Platform(e.to_string()))?;
            started.recv().map_err(|_| WinToastError::NotRegistered)??;
            Ok(Self(tx))
        }

        pub(super) fn run(
            &self,
            call: impl FnOnce() -> windows::core::Result<()> + Send + 'static,
        ) -> Result<(), WinToastError> {
            let (reply, done) = mpsc::sync_channel(1);
            let call = Box::new(move || {
                let _ = reply.send(call());
            });
            self.0
                .send(call)
                .map_err(|_| WinToastError::NotRegistered)?;
            done.recv()
                .map_err(|_| WinToastError::NotRegistered)?
                .map_err(platform("notification"))
        }
    }

    pub(super) fn build(toast: &WinToast) -> windows::core::Result<ToastNotification> {
        let xml = XmlDocument::new()?;
        xml.LoadXml(&HSTRING::from(&toast.xml))?;
        let notification = ToastNotification::CreateToastNotification(&xml)?;
        notification.SetTag(&HSTRING::from(&toast.tag))?;
        notification.SetGroup(&HSTRING::from(&toast.group))?;
        Ok(notification)
    }

    pub(super) fn show(app_id: &str, toast: &WinToast) -> windows::core::Result<()> {
        Manager::CreateToastNotifierWithId(&HSTRING::from(app_id))?.Show(&build(toast)?)
    }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use noxa_client::desktop::{NativeToastRequest, WinToastUserData, build_toast_xml};
    use windows::Win32::System::Com::{
        CLSCTX_LOCAL_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
    };
    use windows::Win32::UI::Notifications::{
        INotificationActivationCallback, NOTIFICATION_USER_INPUT_DATA,
    };
    use windows::core::{GUID, HSTRING, PCWSTR};

    use super::*;

    // Everything but the registry entries and the notification itself, which
    // would show up on the desktop of whoever runs the tests.
    #[test]
    #[allow(unsafe_code)]
    fn windows_reaches_the_activator_and_accepts_the_notification() {
        // Not the class of the real client.
        const CLASS: &str = "7D1C1B0E-52C4-4E55-9F0B-2B6F6B7B7A11";
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let callback: SharedCallback = Arc::new(Mutex::new(Some(Arc::new(
            move |app: &str, args: &str, inputs: &[WinToastUserData]| {
                sink.lock()
                    .unwrap()
                    .push((app.to_owned(), args.to_owned(), inputs.to_vec()));
            },
        ))));
        let worker = win32_impl::Worker::start(&format!("{{{CLASS}}}"), callback).unwrap();

        let class = GUID::try_from(CLASS).unwrap();
        let (key, value) = (HSTRING::from("reply"), HSTRING::from("Grüße"));
        let input = NOTIFICATION_USER_INPUT_DATA {
            Key: PCWSTR(key.as_ptr()),
            Value: PCWSTR(value.as_ptr()),
        };
        // SAFETY: COM is initialized for this thread and all strings outlive
        // the call, which is what the notification platform does.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
            let activator: INotificationActivationCallback =
                CoCreateInstance(&class, None, CLSCTX_LOCAL_SERVER).unwrap();
            activator
                .Activate(&HSTRING::from("app"), &HSTRING::from("args"), &[input])
                .unwrap();
        }
        let input = WinToastUserData {
            key: "reply".to_owned(),
            value: "Grüße".to_owned(),
        };
        assert_eq!(
            *seen.lock().unwrap(),
            [("app".to_owned(), "args".to_owned(), vec![input])]
        );

        for call in [false, true] {
            let toast = WinToast {
                xml: build_toast_xml(&NativeToastRequest {
                    token: "a".repeat(32),
                    conversation: "c".to_owned(),
                    title: "<Ann & Bob>".to_owned(),
                    body: "\"hi\"".to_owned(),
                    replyable: true,
                    call,
                    ..Default::default()
                })
                .unwrap(),
                tag: "tag".to_owned(),
                group: "group".to_owned(),
            };
            worker
                .run(move || win32_impl::build(&toast).map(drop))
                .unwrap();
        }
        assert!(
            worker
                .run(|| {
                    win32_impl::build(&WinToast {
                        xml: "<toast".to_owned(),
                        ..Default::default()
                    })
                    .map(drop)
                })
                .is_err()
        );
    }

    #[test]
    fn nothing_is_shown_before_the_registration() {
        let backend = Win32ToastBackend::new();
        assert_eq!(
            backend.show("app", &WinToast::default()),
            Err(WinToastError::NotRegistered)
        );
    }
}
