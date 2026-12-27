use std::fmt::Write;

use crate::{MetricFamily, MetricType, MetricValue};

/// Prometheus text exposition Content-Type (version 0.0.4).
pub const PROMETHEUS_CONTENT_TYPE: &str =
    "text/plain; version=0.0.4; charset=utf-8; escaping=underscores";

/// OpenMetrics text exposition Content-Type (version 0.0.1).
pub const OPENMETRICS_CONTENT_TYPE: &str =
    "application/openmetrics-text; version=0.0.1; charset=utf-8; escaping=underscores";

/// HTTP response produced by [`crate::Metrics::handle_scrape`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrapeResponse {
    pub status: u16,
    pub content_type: &'static str,
    pub body: String,
}

/// Reports whether an HTTP `Accept` header negotiates OpenMetrics text format.
pub fn accepts_openmetrics(accept: &str) -> bool {
    for part in accept.split(',') {
        let mut segments = part.split(';');
        let Some(media_type) = segments.next() else {
            continue;
        };
        if !media_type
            .trim()
            .eq_ignore_ascii_case("application/openmetrics-text")
        {
            continue;
        }
        let mut rejected = false;
        for param in segments {
            if let Some((k, v)) = param.split_once('=')
                && k.trim().eq_ignore_ascii_case("q")
                && let Ok(q) = v.trim().parse::<f64>()
                && q == 0.0
            {
                rejected = true;
            }
        }
        if !rejected {
            return true;
        }
    }
    false
}

/// Renders gathered metric families in Prometheus 0.0.4 text format.
pub fn render_prometheus(families: &[MetricFamily]) -> String {
    render(families, false)
}

/// Renders gathered metric families in OpenMetrics 1.0.0 text format (ending
/// with `# EOF\n`).
pub fn render_openmetrics(families: &[MetricFamily]) -> String {
    let mut out = render(families, true);
    out.push_str("# EOF\n");
    out
}

fn render(families: &[MetricFamily], openmetrics: bool) -> String {
    let mut out = String::new();
    for family in families {
        if family.metrics.is_empty() {
            continue;
        }
        let header_name = if openmetrics && family.metric_type == MetricType::Counter {
            family
                .name
                .strip_suffix("_total")
                .unwrap_or(family.name.as_str())
        } else {
            family.name.as_str()
        };
        let _ = writeln!(out, "# HELP {header_name} {}", escape_help(&family.help));
        let _ = writeln!(out, "# TYPE {header_name} {}", family.metric_type.as_str());

        for sample in &family.metrics {
            match &sample.value {
                MetricValue::Counter(v) | MetricValue::Gauge(v) => {
                    out.push_str(&family.name);
                    write_labels(&mut out, &sample.labels, None);
                    out.push(' ');
                    write_float(&mut out, *v, openmetrics);
                    out.push('\n');
                }
                MetricValue::Histogram(h) => {
                    for b in &h.buckets {
                        out.push_str(&family.name);
                        out.push_str("_bucket");
                        let bound = format_float(b.upper_bound, openmetrics);
                        write_labels(&mut out, &sample.labels, Some(("le", bound.as_str())));
                        let _ = writeln!(out, " {}", b.cumulative_count);
                    }
                    out.push_str(&family.name);
                    out.push_str("_bucket");
                    write_labels(&mut out, &sample.labels, Some(("le", "+Inf")));
                    let _ = writeln!(out, " {}", h.sample_count);

                    out.push_str(&family.name);
                    out.push_str("_sum");
                    write_labels(&mut out, &sample.labels, None);
                    out.push(' ');
                    write_float(&mut out, h.sample_sum, openmetrics);
                    out.push('\n');

                    out.push_str(&family.name);
                    out.push_str("_count");
                    write_labels(&mut out, &sample.labels, None);
                    let _ = writeln!(out, " {}", h.sample_count);
                }
            }
        }
    }
    out
}

fn write_labels(out: &mut String, labels: &[(String, String)], extra: Option<(&str, &str)>) {
    if labels.is_empty() && extra.is_none() {
        return;
    }
    out.push('{');
    let mut first = true;
    for (k, v) in labels {
        if !first {
            out.push(',');
        }
        first = false;
        out.push_str(k);
        out.push_str("=\"");
        write_escaped_label(out, v);
        out.push('"');
    }
    if let Some((k, v)) = extra {
        if !first {
            out.push(',');
        }
        out.push_str(k);
        out.push_str("=\"");
        write_escaped_label(out, v);
        out.push('"');
    }
    out.push('}');
}

fn escape_help(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            _ => out.push(ch),
        }
    }
    out
}

fn write_escaped_label(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            _ => out.push(ch),
        }
    }
}

fn format_float(v: f64, openmetrics: bool) -> String {
    let mut out = String::new();
    write_float(&mut out, v, openmetrics);
    out
}

fn write_float(out: &mut String, v: f64, openmetrics: bool) {
    if v.is_nan() {
        out.push_str("NaN");
    } else if v.is_infinite() {
        if v.is_sign_positive() {
            out.push_str("+Inf");
        } else {
            out.push_str("-Inf");
        }
    } else if v == 0.0 {
        if openmetrics {
            out.push_str("0.0");
        } else {
            out.push('0');
        }
    } else {
        let s = format!("{v}");
        out.push_str(&s);
        if openmetrics && !s.contains('.') && !s.contains('e') && !s.contains('E') {
            out.push_str(".0");
        }
    }
}
