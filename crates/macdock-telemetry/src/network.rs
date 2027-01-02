//! Zero-elevation Windows network telemetry via `iphlpapi` (`GetIfTable2`, `GetExtendedTcpTable`, `GetExtendedUdpTable`).
//!
//! Provides live RX/TX throughput across active non-loopback/non-tunnel interfaces with RAII
//! `FreeMibTable` cleanup, wraparound-safe counter delta math, and per-PID TCP/UDP socket counts.

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::{offset_of, size_of};
use std::ptr;
use std::time::Instant;

use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
use windows::Win32::NetworkManagement::IpHelper::{
    FreeMibTable, GetExtendedTcpTable, GetExtendedUdpTable, GetIfTable2, IF_TYPE_SOFTWARE_LOOPBACK, IF_TYPE_TUNNEL,
    MIB_IF_ROW2, MIB_IF_TABLE2, MIB_TCP6ROW_OWNER_PID, MIB_TCP6TABLE_OWNER_PID, MIB_TCPROW_OWNER_PID,
    MIB_TCPTABLE_OWNER_PID, MIB_UDP6ROW_OWNER_PID, MIB_UDP6TABLE_OWNER_PID, MIB_UDPROW_OWNER_PID,
    MIB_UDPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_ALL, UDP_TABLE_OWNER_PID,
};
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::Networking::WinSock::{AF_INET, AF_INET6};

/// `MIB_IF_ROW2::InterfaceAndOperStatusFlags` bit 1 (`FilterInterface`).
const IF_FLAG_FILTER_INTERFACE: u8 = 0x02;

/// Upper safety bound (32 MiB) for TCP/UDP extended owner-PID table allocations.
const MAX_NET_TABLE_BYTES: usize = 32 * 1024 * 1024;
/// Upper safety bound for `MIB_IF_TABLE2::NumEntries` to prevent UB on anomalous tables.
const MAX_IF_ENTRIES: usize = 4096;

pub(crate) fn next_net_table_alloc_len(size: u32) -> Option<usize> {
    if size == 0 {
        return None;
    }
    let sz = size as usize;
    if sz > MAX_NET_TABLE_BYTES {
        return None;
    }
    Some(sz.saturating_add(sz / 4).clamp(64, MAX_NET_TABLE_BYTES))
}

/// Per-process network socket counts (IPv4 + IPv6 combined).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PidNetworkStats {
    pub tcp_connections: u32,
    pub udp_endpoints: u32,
}

/// Snapshot of system-wide network throughput and per-process socket counts.
#[derive(Clone, Debug, Default)]
pub struct NetworkTelemetry {
    pub rx_bytes_per_sec: u64,
    pub tx_bytes_per_sec: u64,
    pub active_interfaces: usize,
    pub per_pid: HashMap<u32, PidNetworkStats>,
}

/// RAII guard guaranteeing `FreeMibTable` is called for every non-null `GetIfTable2` allocation.
struct MibTableGuard(*mut MIB_IF_TABLE2);

impl Drop for MibTableGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                FreeMibTable(self.0.cast::<c_void>());
            }
            self.0 = ptr::null_mut();
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct PrevIfOctets {
    in_octets: u64,
    out_octets: u64,
}

/// Compute a safe byte delta between two consecutive monotonic interface octet counters.
///
/// Handles:
/// - Normal monotonic increments (`curr >= prev`).
/// - 64-bit counter wraparound when `prev` is near `u64::MAX`.
/// - 32-bit driver counter wraparound when `prev` is near `u32::MAX`.
/// - Interface resets / reconnects where `curr < prev` far from wrap boundaries (returns `0` to avoid spikes).
pub(crate) fn compute_counter_delta(prev: u64, curr: u64) -> u64 {
    if curr >= prev {
        return curr - prev;
    }

    // 64-bit wraparound window (within 1 TiB of u64::MAX)
    const WRAP64_MARGIN: u64 = 1u64 << 40;
    if prev >= u64::MAX - WRAP64_MARGIN && curr <= WRAP64_MARGIN {
        return curr.wrapping_sub(prev);
    }

    // 32-bit driver counter wraparound window (within 256 MiB of u32::MAX)
    const U32_MAX_U64: u64 = u32::MAX as u64;
    const WRAP32_MARGIN: u64 = 1u64 << 28;
    if (U32_MAX_U64 - WRAP32_MARGIN..=U32_MAX_U64).contains(&prev) && curr <= WRAP32_MARGIN {
        return (U32_MAX_U64 - prev).saturating_add(1).saturating_add(curr);
    }

    // Counter reset (e.g., adapter reset/reconnect) — suppress bogus spike.
    0
}

/// Convert a byte delta over `elapsed_secs` into bytes/sec, saturating safely on invalid inputs.
pub(crate) fn compute_rate_bytes_per_sec(delta_bytes: u64, elapsed_secs: f64) -> u64 {
    if delta_bytes == 0 || !elapsed_secs.is_finite() || elapsed_secs <= 0.0 {
        return 0;
    }
    let rate = (delta_bytes as f64) / elapsed_secs;
    if !rate.is_finite() || rate <= 0.0 {
        0
    } else if rate >= u64::MAX as f64 {
        u64::MAX
    } else {
        rate.round() as u64
    }
}

/// Stateful zero-elevation network sampler tracking interface byte deltas and per-PID socket counts.
pub struct NetworkSampler {
    prev_octets: HashMap<u64, PrevIfOctets>,
    next_octets_scratch: HashMap<u64, PrevIfOctets>,
    last_sample: Option<Instant>,
}

impl Default for NetworkSampler {
    fn default() -> Self {
        Self::new()
    }
}

impl NetworkSampler {
    pub fn new() -> Self {
        Self {
            prev_octets: HashMap::new(),
            next_octets_scratch: HashMap::new(),
            last_sample: None,
        }
    }

    /// Release cached interface octet baselines while parked in standby so wake never produces
    /// stale or averaged throughput spikes on the first sample.
    pub fn reset_for_standby(&mut self) {
        self.prev_octets.clear();
        self.prev_octets.shrink_to_fit();
        self.next_octets_scratch.clear();
        self.next_octets_scratch.shrink_to_fit();
        self.last_sample = None;
    }

    /// Sample live system RX/TX throughput (bytes/sec) and active interface count without
    /// enumerating per-PID TCP/UDP socket tables (lower 1 Hz overhead when `per_pid` is unused).
    pub fn sample_throughput(&mut self) -> NetworkTelemetry {
        let now = Instant::now();
        let elapsed_secs = self
            .last_sample
            .map(|prev| now.saturating_duration_since(prev).as_secs_f64())
            .unwrap_or(0.0);

        let (rx_bps, tx_bps, active_interfaces) = match self.sample_interfaces(elapsed_secs) {
            Some(stats) => {
                self.advance_sample_timestamp(now, true);
                stats
            }
            None => {
                self.advance_sample_timestamp(now, false);
                (0, 0, 0)
            }
        };

        NetworkTelemetry {
            rx_bytes_per_sec: rx_bps,
            tx_bytes_per_sec: tx_bps,
            active_interfaces,
            per_pid: HashMap::new(),
        }
    }

    /// Sample live system RX/TX throughput (bytes/sec), active interface count, and per-PID socket counts.
    ///
    /// Requires no elevation and never panics on restricted hosts.
    pub fn sample(&mut self) -> NetworkTelemetry {
        let mut telemetry = self.sample_throughput();
        collect_tcp_v4_pids(&mut telemetry.per_pid);
        collect_tcp_v6_pids(&mut telemetry.per_pid);
        collect_udp_v4_pids(&mut telemetry.per_pid);
        collect_udp_v6_pids(&mut telemetry.per_pid);
        telemetry
    }

    /// Only advance `last_sample` when `GetIfTable2` succeeded so a transient failure
    /// never compresses the next delta window and produces false zero/spike throughput.
    pub(crate) fn advance_sample_timestamp(&mut self, now: Instant, succeeded: bool) {
        if succeeded {
            self.last_sample = Some(now);
        }
    }

    /// Accumulate wraparound-safe RX/TX deltas from currently active `(luid, in_octets, out_octets)`
    /// samples, deduplicate duplicate LUIDs in the same snapshot, and prune vanished interface LUIDs
    /// so hot-plug churn never grows `prev_octets` unboundedly.
    pub(crate) fn update_interface_counters(
        &mut self,
        samples: impl IntoIterator<Item = (u64, u64, u64)>,
        elapsed_secs: f64,
    ) -> (u64, u64, usize) {
        self.next_octets_scratch.clear();
        let mut total_rx_delta: u64 = 0;
        let mut total_tx_delta: u64 = 0;
        let mut active_interfaces: usize = 0;

        for (luid_key, in_octets, out_octets) in samples {
            if self.next_octets_scratch.contains_key(&luid_key) {
                continue;
            }
            active_interfaces += 1;
            let curr = PrevIfOctets { in_octets, out_octets };
            if let Some(prev) = self.prev_octets.get(&luid_key) {
                total_rx_delta =
                    total_rx_delta.saturating_add(compute_counter_delta(prev.in_octets, curr.in_octets));
                total_tx_delta =
                    total_tx_delta.saturating_add(compute_counter_delta(prev.out_octets, curr.out_octets));
            }
            self.next_octets_scratch.insert(luid_key, curr);
        }

        std::mem::swap(&mut self.prev_octets, &mut self.next_octets_scratch);
        self.next_octets_scratch.clear();

        let cap_limit = self.prev_octets.len().saturating_mul(4).max(32);
        if self.prev_octets.capacity() > cap_limit {
            self.prev_octets.shrink_to(self.prev_octets.len().max(8));
        }
        if self.next_octets_scratch.capacity() > cap_limit {
            self.next_octets_scratch.shrink_to(self.prev_octets.len().max(8));
        }

        let rx_bps = compute_rate_bytes_per_sec(total_rx_delta, elapsed_secs);
        let tx_bps = compute_rate_bytes_per_sec(total_tx_delta, elapsed_secs);
        (rx_bps, tx_bps, active_interfaces)
    }

    fn sample_interfaces(&mut self, elapsed_secs: f64) -> Option<(u64, u64, usize)> {
        let mut raw_table: *mut MIB_IF_TABLE2 = ptr::null_mut();
        let status = unsafe { GetIfTable2(&mut raw_table) };
        if status != NO_ERROR || raw_table.is_null() {
            return None;
        }
        // RAII guard ensures `FreeMibTable` is always called on drop.
        let _guard = MibTableGuard(raw_table);

        let rows = unsafe {
            let num_entries = ((*raw_table).NumEntries as usize).min(MAX_IF_ENTRIES);
            if num_entries == 0 {
                self.prev_octets.clear();
                self.next_octets_scratch.clear();
                return Some((0, 0, 0));
            }
            let base = ptr::addr_of!((*raw_table).Table) as *const MIB_IF_ROW2;
            std::slice::from_raw_parts(base, num_entries)
        };

        let active_samples = rows
            .iter()
            .filter(|row| is_counted_interface(row))
            .map(|row| {
                let luid_key = unsafe { row.InterfaceLuid.Value };
                (luid_key, row.InOctets, row.OutOctets)
            });
        Some(self.update_interface_counters(active_samples, elapsed_secs))
    }
}

fn is_counted_interface(row: &MIB_IF_ROW2) -> bool {
    if row.OperStatus != IfOperStatusUp {
        return false;
    }
    if row.Type == IF_TYPE_SOFTWARE_LOOPBACK || row.Type == IF_TYPE_TUNNEL {
        return false;
    }
    // Exclude NDIS filter pseudo-interfaces to prevent double-counting traffic.
    if (row.InterfaceAndOperStatusFlags._bitfield & IF_FLAG_FILTER_INTERFACE) != 0 {
        return false;
    }
    true
}

fn query_extended_tcp_table(af: u32) -> Option<Vec<u8>> {
    let mut size: u32 = 0;
    let first = unsafe { GetExtendedTcpTable(None, &mut size, false, af, TCP_TABLE_OWNER_PID_ALL, 0) };
    if first != ERROR_INSUFFICIENT_BUFFER.0 && first != NO_ERROR.0 {
        return None;
    }
    if size == 0 {
        return None;
    }

    for _ in 0..3 {
        let alloc_len = next_net_table_alloc_len(size)?;
        let mut buf = vec![0u8; alloc_len];
        let mut req_size = alloc_len as u32;
        let rc = unsafe {
            GetExtendedTcpTable(
                Some(buf.as_mut_ptr().cast::<c_void>()),
                &mut req_size,
                false,
                af,
                TCP_TABLE_OWNER_PID_ALL,
                0,
            )
        };
        if rc == NO_ERROR.0 {
            let valid_len = (req_size as usize).min(buf.len());
            buf.truncate(valid_len);
            return Some(buf);
        }
        if rc == ERROR_INSUFFICIENT_BUFFER.0 {
            let next_size = req_size.max(size.saturating_mul(2));
            if next_size as usize > MAX_NET_TABLE_BYTES || next_size <= size {
                return None;
            }
            size = next_size;
            continue;
        }
        return None;
    }
    None
}

fn query_extended_udp_table(af: u32) -> Option<Vec<u8>> {
    let mut size: u32 = 0;
    let first = unsafe { GetExtendedUdpTable(None, &mut size, false, af, UDP_TABLE_OWNER_PID, 0) };
    if first != ERROR_INSUFFICIENT_BUFFER.0 && first != NO_ERROR.0 {
        return None;
    }
    if size == 0 {
        return None;
    }

    for _ in 0..3 {
        let alloc_len = next_net_table_alloc_len(size)?;
        let mut buf = vec![0u8; alloc_len];
        let mut req_size = alloc_len as u32;
        let rc = unsafe {
            GetExtendedUdpTable(
                Some(buf.as_mut_ptr().cast::<c_void>()),
                &mut req_size,
                false,
                af,
                UDP_TABLE_OWNER_PID,
                0,
            )
        };
        if rc == NO_ERROR.0 {
            let valid_len = (req_size as usize).min(buf.len());
            buf.truncate(valid_len);
            return Some(buf);
        }
        if rc == ERROR_INSUFFICIENT_BUFFER.0 {
            let next_size = req_size.max(size.saturating_mul(2));
            if next_size as usize > MAX_NET_TABLE_BYTES || next_size <= size {
                return None;
            }
            size = next_size;
            continue;
        }
        return None;
    }
    None
}

/// Safely parse a Win32 `MIB_*TABLE_OWNER_PID` byte buffer using `ptr::read_unaligned` and
/// strict checked bounds, clamping inflated `dwNumEntries` counts to what physically fits in `buf`.
pub(crate) fn parse_owner_pid_table<Row>(buf: &[u8], rows_offset: usize, mut on_row: impl FnMut(Row)) {
    let header_min = size_of::<u32>().max(rows_offset);
    let row_size = size_of::<Row>();
    if buf.len() < header_min || row_size == 0 {
        return;
    }
    let count = unsafe { ptr::read_unaligned(buf.as_ptr().cast::<u32>()) } as usize;
    let max_rows = (buf.len() - rows_offset) / row_size;
    let n = count.min(max_rows);
    for i in 0..n {
        let Some(off) = i.checked_mul(row_size).and_then(|o| rows_offset.checked_add(o)) else {
            break;
        };
        let Some(end) = off.checked_add(row_size) else {
            break;
        };
        if end > buf.len() {
            break;
        }
        let row = unsafe { ptr::read_unaligned(buf.as_ptr().add(off).cast::<Row>()) };
        on_row(row);
    }
}

pub(crate) fn parse_tcp_v4_pids(buf: &[u8], out: &mut HashMap<u32, PidNetworkStats>) {
    parse_owner_pid_table::<MIB_TCPROW_OWNER_PID>(buf, offset_of!(MIB_TCPTABLE_OWNER_PID, table), |row| {
        let entry = out.entry(row.dwOwningPid).or_default();
        entry.tcp_connections = entry.tcp_connections.saturating_add(1);
    });
}

pub(crate) fn parse_tcp_v6_pids(buf: &[u8], out: &mut HashMap<u32, PidNetworkStats>) {
    parse_owner_pid_table::<MIB_TCP6ROW_OWNER_PID>(buf, offset_of!(MIB_TCP6TABLE_OWNER_PID, table), |row| {
        let entry = out.entry(row.dwOwningPid).or_default();
        entry.tcp_connections = entry.tcp_connections.saturating_add(1);
    });
}

pub(crate) fn parse_udp_v4_pids(buf: &[u8], out: &mut HashMap<u32, PidNetworkStats>) {
    parse_owner_pid_table::<MIB_UDPROW_OWNER_PID>(buf, offset_of!(MIB_UDPTABLE_OWNER_PID, table), |row| {
        let entry = out.entry(row.dwOwningPid).or_default();
        entry.udp_endpoints = entry.udp_endpoints.saturating_add(1);
    });
}

pub(crate) fn parse_udp_v6_pids(buf: &[u8], out: &mut HashMap<u32, PidNetworkStats>) {
    parse_owner_pid_table::<MIB_UDP6ROW_OWNER_PID>(buf, offset_of!(MIB_UDP6TABLE_OWNER_PID, table), |row| {
        let entry = out.entry(row.dwOwningPid).or_default();
        entry.udp_endpoints = entry.udp_endpoints.saturating_add(1);
    });
}

fn collect_tcp_v4_pids(out: &mut HashMap<u32, PidNetworkStats>) {
    if let Some(buf) = query_extended_tcp_table(AF_INET.0 as u32) {
        parse_tcp_v4_pids(&buf, out);
    }
}

fn collect_tcp_v6_pids(out: &mut HashMap<u32, PidNetworkStats>) {
    if let Some(buf) = query_extended_tcp_table(AF_INET6.0 as u32) {
        parse_tcp_v6_pids(&buf, out);
    }
}

fn collect_udp_v4_pids(out: &mut HashMap<u32, PidNetworkStats>) {
    if let Some(buf) = query_extended_udp_table(AF_INET.0 as u32) {
        parse_udp_v4_pids(&buf, out);
    }
}

fn collect_udp_v6_pids(out: &mut HashMap<u32, PidNetworkStats>) {
    if let Some(buf) = query_extended_udp_table(AF_INET6.0 as u32) {
        parse_udp_v6_pids(&buf, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counter_delta_normal_and_zero() {
        assert_eq!(compute_counter_delta(1_000, 1_000), 0);
        assert_eq!(compute_counter_delta(1_000, 2_500), 1_500);
        assert_eq!(compute_counter_delta(0, 4_096), 4_096);
    }

    #[test]
    fn counter_delta_handles_64bit_wraparound() {
        let prev = u64::MAX - 99;
        let curr = 50;
        // 100 steps to reach 0 + 50 = 150
        assert_eq!(compute_counter_delta(prev, curr), 150);
    }

    #[test]
    fn counter_delta_handles_32bit_driver_wraparound() {
        let prev = (u32::MAX as u64) - 511;
        let curr = 512;
        // 512 steps to wrap past u32::MAX + 512 = 1024
        assert_eq!(compute_counter_delta(prev, curr), 1024);
    }

    #[test]
    fn counter_delta_suppresses_counter_reset_spike() {
        // Adapter counter reset mid-range should not underflow or produce a massive spike.
        assert_eq!(compute_counter_delta(500_000_000, 1_024), 0);
        assert_eq!(compute_counter_delta(u64::MAX / 2, 0), 0);
    }

    #[test]
    fn rate_bytes_per_sec_handles_edge_cases() {
        assert_eq!(compute_rate_bytes_per_sec(10_000, 2.0), 5_000);
        assert_eq!(compute_rate_bytes_per_sec(0, 1.0), 0);
        assert_eq!(compute_rate_bytes_per_sec(10_000, 0.0), 0);
        assert_eq!(compute_rate_bytes_per_sec(10_000, -1.0), 0);
        assert_eq!(compute_rate_bytes_per_sec(10_000, f64::NAN), 0);
        assert_eq!(compute_rate_bytes_per_sec(10_000, f64::INFINITY), 0);
        assert_eq!(compute_rate_bytes_per_sec(u64::MAX, 0.0001), u64::MAX);
    }

    #[test]
    fn network_sampler_smoke_does_not_panic() {
        let mut sampler = NetworkSampler::new();
        let first = sampler.sample();
        // First sample establishes baseline counters, so rates are 0.
        assert_eq!(first.rx_bytes_per_sec, 0);
        assert_eq!(first.tx_bytes_per_sec, 0);
        let _second = sampler.sample();
    }

    #[test]
    fn failed_interface_sample_does_not_advance_last_sample() {
        let mut sampler = NetworkSampler::new();
        let t0 = Instant::now();
        let t1 = t0 + std::time::Duration::from_secs(2);
        let t2 = t0 + std::time::Duration::from_secs(5);

        sampler.advance_sample_timestamp(t0, false);
        assert_eq!(sampler.last_sample, None);

        sampler.advance_sample_timestamp(t1, true);
        assert_eq!(sampler.last_sample, Some(t1));

        // Subsequent failure must preserve t1 so next delta spans the true interval.
        sampler.advance_sample_timestamp(t2, false);
        assert_eq!(sampler.last_sample, Some(t1));
    }

    #[test]
    fn net_table_alloc_len_enforces_bounds() {
        assert_eq!(next_net_table_alloc_len(0), None);
        assert_eq!(next_net_table_alloc_len(16), Some(64));
        assert_eq!(next_net_table_alloc_len(1000), Some(1250));
        assert_eq!(
            next_net_table_alloc_len(MAX_NET_TABLE_BYTES as u32),
            Some(MAX_NET_TABLE_BYTES)
        );
        assert_eq!(next_net_table_alloc_len(MAX_NET_TABLE_BYTES as u32 + 1), None);
        assert_eq!(next_net_table_alloc_len(u32::MAX), None);
    }

    #[test]
    fn sample_throughput_skips_per_pid_enumeration() {
        let mut sampler = NetworkSampler::new();
        let snap = sampler.sample_throughput();
        assert!(snap.per_pid.is_empty());
        assert_eq!(snap.rx_bytes_per_sec, 0);
        assert_eq!(snap.tx_bytes_per_sec, 0);
    }

    #[test]
    fn network_sampler_reset_for_standby_clears_baselines() {
        let mut sampler = NetworkSampler::new();
        sampler.prev_octets.insert(1, PrevIfOctets { in_octets: 100, out_octets: 200 });
        sampler.last_sample = Some(Instant::now());
        sampler.reset_for_standby();
        assert!(sampler.prev_octets.is_empty());
        assert!(sampler.last_sample.is_none());
    }

    #[test]
    fn tcp_and_udp_table_parsers_handle_truncated_unaligned_and_inflated_counts() {
        let mut out = HashMap::new();
        // Empty and sub-header buffers must be ignored safely.
        parse_tcp_v4_pids(&[], &mut out);
        parse_tcp_v4_pids(&[0u8; 3], &mut out);
        parse_tcp_v6_pids(&[0u8; 3], &mut out);
        parse_udp_v4_pids(&[0u8; 3], &mut out);
        parse_udp_v6_pids(&[0u8; 3], &mut out);
        assert!(out.is_empty());

        // Construct an intentionally unaligned TCPv4 buffer (+1 byte offset) claiming u32::MAX rows
        // when only 2 complete rows + 3 trailing truncated bytes physically fit.
        let tcp4_off = offset_of!(MIB_TCPTABLE_OWNER_PID, table);
        let tcp4_row_sz = size_of::<MIB_TCPROW_OWNER_PID>();
        let mut backing = vec![0u8; 1 + tcp4_off + tcp4_row_sz * 2 + 3];
        let unaligned = &mut backing[1..];
        unaligned[..4].copy_from_slice(&u32::MAX.to_ne_bytes());
        let mut r0: MIB_TCPROW_OWNER_PID = unsafe { std::mem::zeroed() };
        r0.dwOwningPid = 4242;
        let mut r1: MIB_TCPROW_OWNER_PID = unsafe { std::mem::zeroed() };
        r1.dwOwningPid = 4242;
        unsafe {
            ptr::write_unaligned(unaligned.as_mut_ptr().add(tcp4_off).cast::<MIB_TCPROW_OWNER_PID>(), r0);
            ptr::write_unaligned(
                unaligned.as_mut_ptr().add(tcp4_off + tcp4_row_sz).cast::<MIB_TCPROW_OWNER_PID>(),
                r1,
            );
        }
        parse_tcp_v4_pids(unaligned, &mut out);
        assert_eq!(out.get(&4242), Some(&PidNetworkStats { tcp_connections: 2, udp_endpoints: 0 }));

        // UDPv6 unaligned buffer with inflated count (999) and 1 valid row.
        let udp6_off = offset_of!(MIB_UDP6TABLE_OWNER_PID, table);
        let udp6_row_sz = size_of::<MIB_UDP6ROW_OWNER_PID>();
        let mut u6_backing = vec![0u8; 1 + udp6_off + udp6_row_sz + 5];
        let u6_unaligned = &mut u6_backing[1..];
        u6_unaligned[..4].copy_from_slice(&999u32.to_ne_bytes());
        let mut ur: MIB_UDP6ROW_OWNER_PID = unsafe { std::mem::zeroed() };
        ur.dwOwningPid = 4242;
        unsafe {
            ptr::write_unaligned(u6_unaligned.as_mut_ptr().add(udp6_off).cast::<MIB_UDP6ROW_OWNER_PID>(), ur);
        }
        parse_udp_v6_pids(u6_unaligned, &mut out);
        assert_eq!(out.get(&4242), Some(&PidNetworkStats { tcp_connections: 2, udp_endpoints: 1 }));
    }

    #[test]
    fn vanished_interfaces_are_pruned_and_hotplug_reconnect_causes_no_spike() {
        let mut sampler = NetworkSampler::new();

        // Tick 1: establish baselines for two interfaces (LUID 10 and 20).
        let (rx0, tx0, cnt0) = sampler.update_interface_counters([(10, 1_000, 2_000), (20, 5_000, 6_000)], 0.0);
        assert_eq!((rx0, tx0, cnt0), (0, 0, 2));
        assert_eq!(sampler.prev_octets.len(), 2);

        // Tick 2: LUID 20 disappears (unplugged), LUID 10 advances by 4000 RX / 2000 TX over 2s.
        let (rx1, tx1, cnt1) = sampler.update_interface_counters([(10, 5_000, 4_000)], 2.0);
        assert_eq!((rx1, tx1, cnt1), (2_000, 1_000, 1));
        assert!(sampler.prev_octets.contains_key(&10));
        assert!(!sampler.prev_octets.contains_key(&20), "vanished LUID must be pruned");

        // Tick 3: LUID 20 reconnects with reset counters (100/200) -> no negative spike; LUID 10 resets too.
        let (rx2, tx2, cnt2) = sampler.update_interface_counters([(10, 50, 100), (20, 100, 200)], 1.0);
        assert_eq!((rx2, tx2, cnt2), (0, 0, 2));

        // Tick 4: duplicate LUID in the same snapshot must not double-count.
        let (rx3, tx3, cnt3) =
            sampler.update_interface_counters([(10, 1_050, 1_100), (10, 1_050, 1_100)], 1.0);
        assert_eq!((rx3, tx3, cnt3), (1_000, 1_000, 1));
        assert_eq!(sampler.prev_octets.len(), 1);
    }

    #[test]
    fn hotplug_churn_keeps_prev_octets_bounded_and_handles_wraparound() {
        let mut sampler = NetworkSampler::new();
        // Simulate 200 ephemeral USB/VPN adapters appearing and vanishing.
        let many: Vec<(u64, u64, u64)> = (1..=200).map(|id| (id, id * 100, id * 200)).collect();
        let (_, _, cnt) = sampler.update_interface_counters(many, 1.0);
        assert_eq!(cnt, 200);
        assert_eq!(sampler.prev_octets.len(), 200);

        // Drop down to 1 active adapter -> vanished 199 LUIDs pruned and capacity bounded.
        let _ = sampler.update_interface_counters([(1, u32::MAX as u64 - 99, u64::MAX - 49)], 1.0);
        assert_eq!(sampler.prev_octets.len(), 1);
        assert!(sampler.prev_octets.capacity() <= 32);

        // Next tick wraps both 32-bit RX and 64-bit TX counters cleanly over 1s.
        let (rx, tx, active) = sampler.update_interface_counters([(1, 100, 50)], 1.0);
        assert_eq!((rx, tx, active), (200, 100, 1));
    }
}
