//! Leitura de sysfs/procfs via `pread` (`read_at`) sem alocação e parsers puros em fatias de bytes.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;

pub const SCRATCH_SMALL: usize = 64;
pub const SCRATCH_STAT: usize = 256;
pub const SCRATCH_MEMINFO: usize = 512;

/// Lê o conteúdo atual de um arquivo virtual (`sysfs`/`procfs`) a partir do offset 0 com `pread`.
/// Não usa `seek`, não aloca e reenvia automaticamente em `EINTR`.
pub fn pread_slice<'a>(file: &File, buf: &'a mut [u8]) -> io::Result<&'a [u8]> {
    loop {
        match file.read_at(buf, 0) {
            Ok(n) => return Ok(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

pub fn trim_ascii(mut s: &[u8]) -> &[u8] {
    while let Some((first, rest)) = s.split_first() {
        if first.is_ascii_whitespace() {
            s = rest;
        } else {
            break;
        }
    }
    while let Some((last, rest)) = s.split_last() {
        if last.is_ascii_whitespace() {
            s = rest;
        } else {
            break;
        }
    }
    s
}

pub fn first_line(buf: &[u8]) -> &[u8] {
    match buf.iter().position(|&b| b == b'\n') {
        Some(pos) => &buf[..pos],
        None => buf,
    }
}

/// Parser inteiro `u64` sem alocação: aceita só dígitos ASCII após trim de whitespace;
/// rejeita sinais (`+`/`-`), lixo textual e overflow com `checked_*`.
pub fn parse_u64_bytes(s: &[u8]) -> Option<u64> {
    let t = trim_ascii(s);
    if t.is_empty() {
        return None;
    }
    let mut val: u64 = 0;
    for &b in t {
        if !b.is_ascii_digit() {
            return None;
        }
        val = val.checked_mul(10)?.checked_add(u64::from(b - b'0'))?;
    }
    Some(val)
}

/// Parser inteiro `i64` sem alocação, aceitando `-` inicial (temperaturas abaixo de zero).
pub fn parse_i64_bytes(s: &[u8]) -> Option<i64> {
    let t = trim_ascii(s);
    let (neg, digits) = match t.first() {
        Some(b'-') => (true, &t[1..]),
        _ => (false, t),
    };
    if digits.is_empty() {
        return None;
    }
    let mut val: i64 = 0;
    for &b in digits {
        if !b.is_ascii_digit() {
            return None;
        }
        val = val.checked_mul(10)?.checked_add(i64::from(b - b'0'))?;
    }
    if neg {
        val.checked_neg()
    } else {
        Some(val)
    }
}

/// Converte m°C (ex.: `43625`) para °C (`43.625`), rejeitando fora de `min_mc..=max_mc`.
pub fn mc_to_celsius_checked(mc: i64, min_mc: i64, max_mc: i64) -> Option<f32> {
    if !(min_mc..=max_mc).contains(&mc) {
        return None;
    }
    Some((mc as f32) / 1000.0)
}

/// Converte µW para W arredondado ao inteiro mais próximo, rejeitando acima de `max_w`.
pub fn uw_to_watts_checked(uw: u64, max_w: u32) -> Option<u32> {
    let w = uw.checked_add(500_000)? / 1_000_000;
    if w > u64::from(max_w) {
        return None;
    }
    u32::try_from(w).ok()
}

/// Converte Hz (hwmon `freq*_input`) para MHz inteiros (`<= max_mhz`).
pub fn hz_to_mhz_checked(hz: u64, max_mhz: u32) -> Option<u32> {
    let mhz = hz / 1_000_000;
    if mhz > u64::from(max_mhz) {
        return None;
    }
    u32::try_from(mhz).ok()
}

/// Converte kHz (cpufreq `*_freq`) para MHz inteiros, ignorando 0 (policies offline) e `> max_mhz`.
pub fn khz_to_mhz_checked(khz: u64, max_mhz: u32) -> Option<u32> {
    let mhz = khz / 1000;
    if mhz == 0 || mhz > u64::from(max_mhz) {
        return None;
    }
    u32::try_from(mhz).ok()
}

/// Parse da primeira linha agregada `cpu ...` de `/proc/stat`.
/// Retorna `(total_jiffies, idle_all_jiffies)` onde `idle_all = idle + iowait`.
/// Requer ao menos `user, nice, system, idle`; demais campos ausentes são tratados como 0.
pub fn parse_cpu_stat(buf: &[u8]) -> Option<(u64, u64)> {
    let line = first_line(buf);
    let rest = line.strip_prefix(b"cpu")?;
    if !matches!(rest.first(), Some(b' ') | Some(b'\t')) {
        return None;
    }
    let mut fields = [0u64; 8];
    let mut count = 0usize;
    for part in rest.split(|b| *b == b' ' || *b == b'\t') {
        if part.is_empty() {
            continue;
        }
        if count >= fields.len() {
            break;
        }
        fields[count] = parse_u64_bytes(part)?;
        count += 1;
    }
    if count < 4 {
        return None;
    }
    let total = fields[..count].iter().try_fold(0u64, |acc, &v| acc.checked_add(v))?;
    let iowait = if count > 4 { fields[4] } else { 0 };
    let idle_all = fields[3].checked_add(iowait)?;
    if idle_all > total {
        return None;
    }
    Some((total, idle_all))
}

/// Calcula uso de CPU (%) entre duas amostras de `(total, idle_all)`.
/// Retorna `None` se contadores diminuíram (reset/wrap) ou delta total é zero.
pub fn cpu_usage_percent(prev: (u64, u64), cur: (u64, u64)) -> Option<u8> {
    let d_total = cur.0.checked_sub(prev.0)?;
    let d_idle = cur.1.checked_sub(prev.1)?;
    if d_total == 0 || d_idle > d_total {
        return None;
    }
    let busy = d_total - d_idle;
    let pct = (u128::from(busy) * 100) / u128::from(d_total);
    Some(u8::try_from(pct).unwrap_or(100).min(100))
}

fn parse_first_number_field(s: &[u8]) -> Option<u64> {
    let t = trim_ascii(s);
    let end = t.iter().position(|b| b.is_ascii_whitespace()).unwrap_or(t.len());
    parse_u64_bytes(&t[..end])
}

/// Calcula uso (%) do pool de memória unificada GDDR6:
/// `(MemTotal - MemAvailable) / MemTotal * 100`.
/// Se `MemAvailable` não estiver presente, usa `MemFree + Buffers + Cached`.
/// Protege divisão por zero (`total == 0`), `available > total` e overflow.
pub fn parse_meminfo_used_percent(buf: &[u8]) -> Option<u8> {
    let mut total_kb: Option<u64> = None;
    let mut avail_kb: Option<u64> = None;
    let mut free_kb: Option<u64> = None;
    let mut buffers_kb: u64 = 0;
    let mut cached_kb: u64 = 0;

    for line in buf.split(|b| *b == b'\n') {
        if let Some(rest) = line.strip_prefix(b"MemTotal:") {
            total_kb = parse_first_number_field(rest);
        } else if let Some(rest) = line.strip_prefix(b"MemAvailable:") {
            avail_kb = parse_first_number_field(rest);
        } else if let Some(rest) = line.strip_prefix(b"MemFree:") {
            free_kb = parse_first_number_field(rest);
        } else if let Some(rest) = line.strip_prefix(b"Buffers:") {
            buffers_kb = parse_first_number_field(rest).unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix(b"Cached:") {
            cached_kb = parse_first_number_field(rest).unwrap_or(0);
        }
    }

    let total = total_kb?;
    if total == 0 {
        return None;
    }
    let available = match avail_kb {
        Some(a) => a,
        None => free_kb?.saturating_add(buffers_kb).saturating_add(cached_kb),
    };
    let used = total.saturating_sub(available.min(total));
    let pct = (u128::from(used) * 100) / u128::from(total);
    Some(u8::try_from(pct).unwrap_or(100).min(100))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn parse_u64_accepts_real_hwmon_strings() {
        assert_eq!(parse_u64_bytes(b"43625\n"), Some(43625));
        assert_eq!(parse_u64_bytes(b"  38515000\n"), Some(38515000));
        assert_eq!(parse_u64_bytes(b"1000000000\n"), Some(1_000_000_000));
        assert_eq!(parse_u64_bytes(b"0"), Some(0));
        assert_eq!(parse_u64_bytes(b"00042\n"), Some(42));
    }

    #[test]
    fn parse_u64_rejects_hostile_inputs() {
        for bad in [
            &b""[..],
            b"\n",
            b"   ",
            b"-5\n",
            b"+42\n",
            b"abc\n",
            b"45.5\n",
            b"42\n99\n",
            b"18446744073709551616\n",
            b"999999999999999999999999999999\n",
        ] {
            assert_eq!(parse_u64_bytes(bad), None, "input {bad:?}");
        }
    }

    #[test]
    fn parse_i64_handles_negative_temperatures_and_overflow() {
        assert_eq!(parse_i64_bytes(b"-5000\n"), Some(-5000));
        assert_eq!(parse_i64_bytes(b"45000\n"), Some(45000));
        assert_eq!(parse_i64_bytes(b"-\n"), None);
        assert_eq!(parse_i64_bytes(b"--5"), None);
        assert_eq!(parse_i64_bytes(b"-9223372036854775808"), None);
        assert_eq!(parse_i64_bytes(b"9223372036854775808"), None);
        assert_eq!(parse_i64_bytes(b"0"), Some(0));
    }

    #[test]
    fn unit_conversions_are_bounded() {
        assert_eq!(mc_to_celsius_checked(43625, -20_000, 125_000), Some(43.625));
        assert_eq!(mc_to_celsius_checked(-2500, -20_000, 125_000), Some(-2.5));
        assert_eq!(mc_to_celsius_checked(797_000, -20_000, 125_000), None);
        assert_eq!(mc_to_celsius_checked(130_000, -20_000, 125_000), None);

        assert_eq!(uw_to_watts_checked(38_515_000, 500), Some(39));
        assert_eq!(uw_to_watts_checked(13_594_500, 500), Some(14));
        assert_eq!(uw_to_watts_checked(38_440_000, 500), Some(38));
        assert_eq!(uw_to_watts_checked(600_000_000, 500), None);
        assert_eq!(uw_to_watts_checked(u64::MAX, 500), None);

        assert_eq!(hz_to_mhz_checked(1_000_000_000, 10_000), Some(1000));
        assert_eq!(hz_to_mhz_checked(20_000_000_000, 10_000), None);

        assert_eq!(khz_to_mhz_checked(3_842_000, 10_000), Some(3842));
        assert_eq!(khz_to_mhz_checked(0, 10_000), None);
        assert_eq!(khz_to_mhz_checked(50_000_000, 10_000), None);
    }

    #[test]
    fn cpu_stat_parses_real_line() {
        // Linha real capturada nesta BC-250:
        let real = b"cpu  441762 8893 54285 4341337 2111 300 400 12 0 0\ncpu0  28000 100 3400 270000 100 20 30 1 0 0\n";
        let (total, idle_all) = parse_cpu_stat(real).expect("valid /proc/stat line");
        assert_eq!(idle_all, 4341337 + 2111);
        assert_eq!(total, 441762 + 8893 + 54285 + 4341337 + 2111 + 300 + 400 + 12);
    }

    #[test]
    fn cpu_stat_rejects_malformed_and_overflowing_lines() {
        assert_eq!(parse_cpu_stat(b""), None);
        assert_eq!(parse_cpu_stat(b"cpu0 1 2 3 4\n"), None);
        assert_eq!(parse_cpu_stat(b"cpux 1 2 3 4\n"), None);
        assert_eq!(parse_cpu_stat(b"cpu 1 2 3\n"), None);
        assert_eq!(parse_cpu_stat(b"cpu 1 2 3 abc\n"), None);
        assert_eq!(parse_cpu_stat(b"cpu 1 2 3\n"), None);
        // Overflow de total (u64::MAX + 1)
        assert_eq!(parse_cpu_stat(b"cpu 18446744073709551615 1 0 1 0 0 0 0\n"), None);
        // Overflow em idle + iowait é impedido pelo próprio total (idle_all <= total)
        assert_eq!(parse_cpu_stat(b"cpu 10 10\n"), None);
    }

    #[test]
    fn cpu_stat_handles_four_fields_without_iowait() {
        let (total, idle_all) = parse_cpu_stat(b"cpu 100 0 100 800\n").expect("4 fields valid");
        assert_eq!(total, 1000);
        assert_eq!(idle_all, 800);
    }

    #[test]
    fn cpu_usage_percent_math_and_edge_cases() {
        let prev = (1000, 800);
        let cur = (1100, 850); // total +100, idle +50 -> 50% uso
        assert_eq!(cpu_usage_percent(prev, cur), Some(50));

        // 100% busy
        assert_eq!(cpu_usage_percent((1000, 500), (1100, 500)), Some(100));
        // 0% busy
        assert_eq!(cpu_usage_percent((1000, 500), (1100, 600)), Some(0));
        // delta total 0 -> None (evita divisão por zero)
        assert_eq!(cpu_usage_percent((1000, 500), (1000, 500)), None);
        // contadores decrescentes -> None (sem underflow de u64)
        assert_eq!(cpu_usage_percent((2000, 900), (1000, 500)), None);
        assert_eq!(cpu_usage_percent((1000, 900), (1100, 500)), None);
        // idle delta > total delta -> None
        assert_eq!(cpu_usage_percent((1000, 100), (1050, 200)), None);
    }

    #[test]
    fn meminfo_uses_memavailable_for_unified_gddr6() {
        let sample = b"MemTotal:       15562708 kB\nMemFree:         5503852 kB\nMemAvailable:   12402844 kB\nBuffers:             220 kB\nCached:          5209748 kB\nSwapCached:        28264 kB\n";
        // used = 15562708 - 12402844 = 3159864 kB -> 3159864 / 15562708 = ~20.3%
        assert_eq!(parse_meminfo_used_percent(sample), Some(20));
    }

    #[test]
    fn meminfo_fallback_and_hostile_cases() {
        // Sem MemAvailable: (MemTotal - (MemFree + Buffers + Cached)) / MemTotal
        let no_avail = b"MemTotal: 10000 kB\nMemFree: 2000 kB\nBuffers: 500 kB\nCached: 2500 kB\n";
        assert_eq!(parse_meminfo_used_percent(no_avail), Some(50));

        // MemAvailable > MemTotal (não pode gerar underflow)
        let weird = b"MemTotal: 1000 kB\nMemAvailable: 5000 kB\n";
        assert_eq!(parse_meminfo_used_percent(weird), Some(0));

        // MemTotal = 0 (divisão por zero)
        assert_eq!(parse_meminfo_used_percent(b"MemTotal: 0 kB\nMemAvailable: 0 kB\n"), None);
        assert_eq!(parse_meminfo_used_percent(b""), None);
        assert_eq!(parse_meminfo_used_percent(b"MemTotal: abc\n"), None);

        // Valores gigantes (saturating math nunca entra em pânico)
        let huge = b"MemTotal: 18446744073709551615\nMemAvailable: 1\n";
        // (u64::MAX - 1) * 100 / u64::MAX = 99.999... -> piso 99 (u128 calcula sem overflow).
        assert_eq!(parse_meminfo_used_percent(huge), Some(99));

        // Só SwapCached não pode ser confundido com Cached
        let swap_cached = b"MemTotal: 10000\nMemFree: 2000\nSwapCached: 9999999\n";
        assert_eq!(parse_meminfo_used_percent(swap_cached), Some(80));
    }

    #[test]
    fn pread_reads_same_open_file_repeatedly() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("deepcool_test_pread_{}.txt", std::process::id()));
        {
            let mut f = File::create(&path).expect("create temp file");
            f.write_all(b"43625\n").expect("write temp file");
        }
        let f = File::open(&path).expect("open temp file");
        let mut buf = [0u8; SCRATCH_SMALL];
        assert_eq!(
            parse_u64_bytes(first_line(pread_slice(&f, &mut buf).expect("pread 1"))),
            Some(43625)
        );
        assert_eq!(
            parse_u64_bytes(first_line(pread_slice(&f, &mut buf).expect("pread 2"))),
            Some(43625)
        );
        let _ = std::fs::remove_file(&path);
    }
}
