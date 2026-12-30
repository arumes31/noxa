//! `process_*` metrics of the server process, with the names and meaning of
//! Prometheus' process collector. Read from `/proc`; empty elsewhere.

use std::fs;

use crate::{MetricFamily, MetricSample, MetricType, MetricValue};

/// `/proc` counts time in `USER_HZ`, 100 on every architecture noXa ships for.
const TICKS_PER_SECOND: f64 = 100.0;

pub(crate) fn families() -> Vec<MetricFamily> {
    let read = |path: &str| fs::read_to_string(path).unwrap_or_default();
    parse(
        &read("/proc/self/stat"),
        &read("/proc/self/status"),
        &read("/proc/stat"),
        &read("/proc/self/limits"),
        &read("/proc/self/net/netstat"),
        // The directory being listed is itself an open descriptor.
        fs::read_dir("/proc/self/fd")
            .ok()
            .map(|entries| entries.count().saturating_sub(1)),
    )
}

fn parse(
    stat: &str,
    status: &str,
    system_stat: &str,
    limits: &str,
    netstat: &str,
    open_fds: Option<usize>,
) -> Vec<MetricFamily> {
    // The command name may hold spaces and parentheses; fields count from its end.
    let fields: Vec<f64> = stat
        .rsplit_once(')')
        .map(|(_, rest)| {
            rest.split_whitespace()
                .map(|field| field.parse().unwrap_or(0.0))
                .collect()
        })
        .unwrap_or_default();
    let field = |number: usize| fields.get(number - 3).copied();
    let line_value = |text: &str, key: &str| -> Option<f64> {
        text.lines()
            .find_map(|line| line.strip_prefix(key))?
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    };
    let limit = |key: &str| -> Option<f64> {
        let soft = limits
            .lines()
            .find_map(|line| line.strip_prefix(key))?
            .split_whitespace()
            .next()?;
        if soft == "unlimited" {
            Some(u64::MAX as f64)
        } else {
            soft.parse().ok()
        }
    };
    let octets = |name: &str| -> Option<f64> {
        let mut rows = netstat.lines().filter_map(|l| l.strip_prefix("IpExt:"));
        let (names, values) = (rows.next()?, rows.next()?);
        names
            .split_whitespace()
            .zip(values.split_whitespace())
            .find(|(n, _)| *n == name)?
            .1
            .parse()
            .ok()
    };
    let counter = MetricValue::Counter as fn(f64) -> MetricValue;
    let gauge = MetricValue::Gauge as fn(f64) -> MetricValue;

    [
        (
            "process_cpu_seconds_total",
            "Total user and system CPU time spent in seconds.",
            counter,
            field(14)
                .zip(field(15))
                .map(|(user, system)| (user + system) / TICKS_PER_SECOND),
        ),
        (
            "process_max_fds",
            "Maximum number of open file descriptors.",
            gauge,
            limit("Max open files"),
        ),
        (
            "process_network_receive_bytes_total",
            "Number of bytes received by the process over the network.",
            counter,
            octets("InOctets"),
        ),
        (
            "process_network_transmit_bytes_total",
            "Number of bytes sent by the process over the network.",
            counter,
            octets("OutOctets"),
        ),
        (
            "process_open_fds",
            "Number of open file descriptors.",
            gauge,
            open_fds.map(|n| n as f64),
        ),
        (
            "process_resident_memory_bytes",
            "Resident memory size in bytes.",
            gauge,
            line_value(status, "VmRSS:").map(|kib| kib * 1024.0),
        ),
        (
            "process_start_time_seconds",
            "Start time of the process since unix epoch in seconds.",
            gauge,
            line_value(system_stat, "btime ")
                .zip(field(22))
                .map(|(boot, start)| boot + start / TICKS_PER_SECOND),
        ),
        (
            "process_virtual_memory_bytes",
            "Virtual memory size in bytes.",
            gauge,
            field(23),
        ),
        (
            "process_virtual_memory_max_bytes",
            "Maximum amount of virtual memory available in bytes.",
            gauge,
            limit("Max address space"),
        ),
    ]
    .into_iter()
    .filter_map(|(name, help, kind, value)| {
        let value = kind(value?);
        Some(MetricFamily {
            name: name.to_owned(),
            help: help.to_owned(),
            metric_type: match value {
                MetricValue::Counter(_) => MetricType::Counter,
                _ => MetricType::Gauge,
            },
            metrics: vec![MetricSample {
                labels: Vec::new(),
                value,
            }],
        })
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_proc_formats() {
        let families = parse(
            "7 (no xa) x) S 1 7 7 0 -1 4194560 100 0 0 0 250 50 0 0 20 0 9 0 1000 4096000 321 0",
            "Name:\tnoxa\nVmRSS:\t    2048 kB\n",
            "cpu  1 2 3\nbtime 1700000000\n",
            "Max open files            1024                 524288               files\n\
             Max address space         unlimited            unlimited            bytes\n",
            "TcpExt: A B\nTcpExt: 1 2\nIpExt: InNoRoutes InOctets OutOctets\nIpExt: 0 111 222\n",
            Some(12),
        );
        let got: Vec<(&str, f64)> = families
            .iter()
            .map(|f| match f.metrics[0].value {
                MetricValue::Counter(v) | MetricValue::Gauge(v) => (f.name.as_str(), v),
                MetricValue::Histogram(_) => panic!("histogram"),
            })
            .collect();
        assert_eq!(
            got,
            [
                ("process_cpu_seconds_total", 3.0),
                ("process_max_fds", 1024.0),
                ("process_network_receive_bytes_total", 111.0),
                ("process_network_transmit_bytes_total", 222.0),
                ("process_open_fds", 12.0),
                ("process_resident_memory_bytes", 2_097_152.0),
                ("process_start_time_seconds", 1_700_000_010.0),
                ("process_virtual_memory_bytes", 4_096_000.0),
                ("process_virtual_memory_max_bytes", u64::MAX as f64),
            ]
        );
        assert!(parse("", "", "", "", "", None).is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn this_process_reports_everything() {
        assert_eq!(families().len(), 9);
    }
}
