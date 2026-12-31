//! Descoberta dinâmica de `hwmon` por `name` e seleção de canais por `*_label`.
//! Nunca assume `hwmon3`/`hwmon5` e ignora `hidpp_battery_*` e `nvme`.
//! Alocações neste módulo ocorrem apenas na descoberta (startup ou cooldown de falha), nunca por leitura.

use std::fs::{self, File};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

use super::io::{first_line, parse_i64_bytes, parse_u64_bytes, pread_slice, SCRATCH_SMALL};

pub const HWMON_ROOT: &str = "/sys/class/hwmon";
pub const CPUFREQ_ROOT: &str = "/sys/devices/system/cpu/cpufreq";

/// Arquivo previamente aberto para leituras repetidas via `pread` (sem `open` por ciclo).
pub struct FileSensor {
    pub file: File,
}

impl FileSensor {
    pub fn from_path(path: PathBuf) -> Option<Self> {
        File::open(&path).ok().map(|file| Self { file })
    }

    pub fn from_dir_channel(dir: &Path, prefix: &str, index: u32) -> Option<Self> {
        Self::from_path(dir.join(format!("{prefix}{index}_input")))
    }

    pub fn read_u64(&self, scratch: &mut [u8]) -> Option<u64> {
        let data = pread_slice(&self.file, scratch).ok()?;
        parse_u64_bytes(first_line(data))
    }

    pub fn read_i64(&self, scratch: &mut [u8]) -> Option<i64> {
        let data = pread_slice(&self.file, scratch).ok()?;
        parse_i64_bytes(first_line(data))
    }
}

pub fn is_indexed_name(name: &str, prefix: &str) -> bool {
    match name.strip_prefix(prefix) {
        Some(suffix) => !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()),
        None => false,
    }
}

fn sorted_child_dirs(root: &Path, prefix: &str) -> Vec<PathBuf> {
    let mut dirs: Vec<(u32, PathBuf)> = Vec::new();
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else { continue };
            if !is_indexed_name(name_str, prefix) {
                continue;
            }
            if let Ok(num) = name_str[prefix.len()..].parse::<u32>() {
                dirs.push((num, entry.path()));
            }
        }
    }
    dirs.sort_by_key(|(num, _)| *num);
    dirs.into_iter().map(|(_, p)| p).collect()
}

fn read_label_or_name(path: &Path) -> String {
    fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

#[derive(Debug, Default, Clone)]
pub struct NamedHwmonDirs {
    pub k10temp: Option<PathBuf>,
    pub amdgpu: Option<PathBuf>,
    pub bc250_vrm: Option<PathBuf>,
    pub nct6686: Option<PathBuf>,
}

/// Varre `<hwmon_root>/hwmon*/name` casando por nome do driver, nunca pelo número do `hwmon`.
/// Ignora explicitamente `hidpp_battery*` e `nvme*`.
pub fn discover_named_dirs(root: &Path) -> NamedHwmonDirs {
    let mut out = NamedHwmonDirs::default();
    for dir in sorted_child_dirs(root, "hwmon") {
        let name = read_label_or_name(&dir.join("name"));
        if name.is_empty() || name.starts_with("hidpp_battery") || name.starts_with("nvme") {
            continue;
        }
        match name.as_str() {
            "k10temp" if out.k10temp.is_none() => out.k10temp = Some(dir),
            "amdgpu" if out.amdgpu.is_none() => out.amdgpu = Some(dir),
            "bc250_vrm" if out.bc250_vrm.is_none() => out.bc250_vrm = Some(dir),
            "nct6686" if out.nct6686.is_none() => out.nct6686 = Some(dir),
            _ => {}
        }
    }
    out
}

/// Coleta canais `(índice, label)` de `<prefix><i>_input` existentes em `dir`.
pub fn collect_channels(dir: &Path, prefix: &str, range: RangeInclusive<u32>) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    for i in range {
        if !dir.join(format!("{prefix}{i}_input")).exists() {
            continue;
        }
        let label = read_label_or_name(&dir.join(format!("{prefix}{i}_label")));
        out.push((i, label));
    }
    out
}

/// Busca índice de canal pelo label (exato case-insensitive primeiro, substring depois).
pub fn find_by_label(channels: &[(u32, String)], want: &str) -> Option<u32> {
    for &(idx, ref label) in channels {
        if label.eq_ignore_ascii_case(want) {
            return Some(idx);
        }
    }
    let needle = want.to_ascii_lowercase();
    for &(idx, ref label) in channels {
        if !label.is_empty() && label.to_ascii_lowercase().contains(&needle) {
            return Some(idx);
        }
    }
    None
}

fn pick_channel(dir: &Path, prefix: &str, range: RangeInclusive<u32>, want_label: &str, fallback: u32) -> u32 {
    let channels = collect_channels(dir, prefix, range);
    find_by_label(&channels, want_label).unwrap_or(fallback)
}

pub fn open_k10temp_temp(root: &Path) -> Option<FileSensor> {
    let dirs = discover_named_dirs(root);
    let dir = dirs.k10temp?;
    let idx = pick_channel(&dir, "temp", 1..=8, "Tctl", 1);
    FileSensor::from_dir_channel(&dir, "temp", idx)
}

pub struct AmdGpuSensors {
    pub temp: Option<FileSensor>,
    pub freq: Option<FileSensor>,
    pub power_ppt: Option<FileSensor>,
    pub busy: Option<FileSensor>,
}

pub fn discover_amdgpu(root: &Path) -> AmdGpuSensors {
    let dir = discover_named_dirs(root).amdgpu;
    let Some(dir) = dir else {
        return AmdGpuSensors {
            temp: None,
            freq: None,
            power_ppt: None,
            busy: None,
        };
    };

    let temp_idx = pick_channel(&dir, "temp", 1..=8, "edge", 1);
    let freq_idx = pick_channel(&dir, "freq", 1..=4, "sclk", 1);
    let power_idx = pick_channel(&dir, "power", 1..=4, "PPT", 1);

    // amdgpu expõe `power{N}_average` (média PPT suavizada) e `power{N}_input` (instantâneo);
    // preferimos a média PPT.
    let avg_path = dir.join(format!("power{power_idx}_average"));
    let power_ppt = FileSensor::from_path(avg_path).or_else(|| FileSensor::from_dir_channel(&dir, "power", power_idx));

    // `device` é symlink para o dispositivo PCI do amdgpu — resolve sem fixar `card0`/`card1`.
    let busy = fs::canonicalize(dir.join("device"))
        .ok()
        .and_then(|dev_dir| FileSensor::from_path(dev_dir.join("gpu_busy_percent")));

    AmdGpuSensors {
        temp: FileSensor::from_dir_channel(&dir, "temp", temp_idx),
        freq: FileSensor::from_dir_channel(&dir, "freq", freq_idx),
        power_ppt,
        busy,
    }
}

/// Escolhe qual fan do `nct6686` exibir.
/// `fans` = `(índice do canal, label, RPM inicial)`.
///
/// Prioridade:
/// 1. `preferred_label` (match exato case-insensitive, depois substring);
/// 2. `CPU Fan` com RPM > 0;
/// 3. `Pump Fan` com RPM > 0;
/// 4. Qualquer fan com RPM > 0 (maior RPM);
/// 5. Fallback: `CPU Fan` (mesmo em 0), `Pump Fan`, ou menor índice existente.
pub fn choose_fan(fans: &[(u32, String, u64)], preferred_label: Option<&str>) -> Option<u32> {
    if fans.is_empty() {
        return None;
    }
    if let Some(pref) = preferred_label {
        if let Some(&(idx, _, _)) = fans.iter().find(|(_, l, _)| l.eq_ignore_ascii_case(pref)) {
            return Some(idx);
        }
        let needle = pref.to_ascii_lowercase();
        if let Some(&(idx, _, _)) = fans
            .iter()
            .find(|(_, l, _)| !l.is_empty() && l.to_ascii_lowercase().contains(&needle))
        {
            return Some(idx);
        }
    }

    let label_has = |label: &str, needle: &str| label.to_ascii_lowercase().contains(needle);

    if let Some(&(idx, _, _)) = fans.iter().find(|(_, l, rpm)| *rpm > 0 && label_has(l, "cpu fan")) {
        return Some(idx);
    }
    if let Some(&(idx, _, _)) = fans.iter().find(|(_, l, rpm)| *rpm > 0 && label_has(l, "pump fan")) {
        return Some(idx);
    }
    if let Some(best) = fans
        .iter()
        .filter(|(_, _, rpm)| *rpm > 0)
        .max_by_key(|(_, _, rpm)| *rpm)
        .map(|t| t.0)
    {
        return Some(best);
    }
    if let Some(&(idx, _, _)) = fans.iter().find(|(_, l, _)| label_has(l, "cpu fan")) {
        return Some(idx);
    }
    if let Some(&(idx, _, _)) = fans.iter().find(|(_, l, _)| label_has(l, "pump fan")) {
        return Some(idx);
    }
    fans.first().map(|&(idx, _, _)| idx)
}

pub fn discover_fan(root: &Path, preferred_label: Option<&str>) -> Option<FileSensor> {
    let dir = discover_named_dirs(root).nct6686?;
    let channels = collect_channels(&dir, "fan", 1..=16);
    let mut fans = Vec::with_capacity(channels.len());
    for (idx, label) in channels {
        let rpm = FileSensor::from_dir_channel(&dir, "fan", idx)
            .and_then(|fsensor| {
                let mut scratch = [0u8; SCRATCH_SMALL];
                fsensor.read_u64(&mut scratch)
            })
            .unwrap_or(0);
        fans.push((idx, label, rpm));
    }
    let chosen = choose_fan(&fans, preferred_label)?;
    FileSensor::from_dir_channel(&dir, "fan", chosen)
}

pub fn discover_cpu_freq_policies(root: &Path) -> Vec<FileSensor> {
    let mut sensors = Vec::new();
    for policy_dir in sorted_child_dirs(root, "policy") {
        if sensors.len() >= 64 {
            break;
        }
        // Ambos os arquivos estão em kHz: cpuinfo_avg_freq reflete o clock médio real (inclusive boost SMU).
        let avg = FileSensor::from_path(policy_dir.join("cpuinfo_avg_freq"));
        let scaling = || FileSensor::from_path(policy_dir.join("scaling_cur_freq"));
        if let Some(sensor) = avg.or_else(scaling) {
            sensors.push(sensor);
        }
    }
    sensors
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_test_dir(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "deepcool_hwmon_{tag}_{}_{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&base).expect("create test dir");
        base
    }

    fn write_file(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dir");
        }
        let mut f = File::create(path).expect("create file");
        f.write_all(content.as_bytes()).expect("write file");
    }

    #[test]
    fn indexed_name_validation() {
        assert!(is_indexed_name("hwmon0", "hwmon"));
        assert!(is_indexed_name("hwmon12", "hwmon"));
        assert!(is_indexed_name("policy0", "policy"));
        assert!(!is_indexed_name("hwmon", "hwmon"));
        assert!(!is_indexed_name("hwmona", "hwmon"));
        assert!(!is_indexed_name("hwmon1x", "hwmon"));
        assert!(!is_indexed_name("policy", "policy"));
    }

    #[test]
    fn discovers_by_name_ignoring_numbers_and_unwanted_drivers() {
        let root = temp_test_dir("names");
        write_file(&root.join("hwmon9/name"), "amdgpu\n");
        write_file(&root.join("hwmon1/name"), "hidpp_battery_0\n");
        write_file(&root.join("hwmon0/name"), "nvme\n");
        write_file(&root.join("hwmon4/name"), "k10temp\n");
        write_file(&root.join("hwmon7/name"), "bc250_vrm\n");
        write_file(&root.join("hwmon2/name"), "nct6686\n");

        let dirs = discover_named_dirs(&root);
        assert_eq!(dirs.amdgpu, Some(root.join("hwmon9")));
        assert_eq!(dirs.k10temp, Some(root.join("hwmon4")));
        assert_eq!(dirs.bc250_vrm, Some(root.join("hwmon7")));
        assert_eq!(dirs.nct6686, Some(root.join("hwmon2")));

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn label_matching_exact_then_substring() {
        let ch = vec![
            (1, "CPU Fan".to_string()),
            (2, "Pump Fan".to_string()),
            (3, "System Fan #1".to_string()),
        ];
        assert_eq!(find_by_label(&ch, "pump fan"), Some(2));
        assert_eq!(find_by_label(&ch, "Fan"), Some(1)); // substring pega o primeiro
        assert_eq!(find_by_label(&ch, "System"), Some(3));
        assert_eq!(find_by_label(&ch, "nonexistent"), None);
    }

    #[test]
    fn fan_choice_handles_zero_cpu_fan_real_bc250_case() {
        // Caso real da máquina: fan1 CPU Fan = 0 RPM, fan2 Pump Fan = 1305 RPM.
        let fans = vec![
            (1, "CPU Fan".to_string(), 0),
            (2, "Pump Fan".to_string(), 1305),
            (3, "System Fan #1".to_string(), 800),
        ];
        assert_eq!(choose_fan(&fans, None), Some(2));
        assert_eq!(choose_fan(&fans, Some("CPU Fan")), Some(1));
        assert_eq!(choose_fan(&fans, Some("pump")), Some(2));

        // CPU Fan girando passa a ter prioridade sem override.
        let fans_active = vec![(1, "CPU Fan".to_string(), 900), (2, "Pump Fan".to_string(), 1305)];
        assert_eq!(choose_fan(&fans_active, None), Some(1));

        // Sem CPU/Pump Fan, escolhe maior RPM > 0.
        let sys_fans = vec![
            (3, "System Fan #1".to_string(), 700),
            (4, "System Fan #2".to_string(), 1100),
        ];
        assert_eq!(choose_fan(&sys_fans, None), Some(4));

        // Todos em 0 RPM -> fallback determinístico.
        let stopped = vec![(2, "Pump Fan".to_string(), 0), (1, "CPU Fan".to_string(), 0)];
        assert_eq!(choose_fan(&stopped, None), Some(1));
        assert_eq!(choose_fan(&[], None), None);
    }

    #[test]
    fn amdgpu_discovery_uses_labels_and_device_symlink() {
        let root = temp_test_dir("amd");
        let amd = root.join("hwmon5");
        let dev_real = root.join("pci_dev");
        fs::create_dir_all(&dev_real).expect("mkdir dev");
        write_file(&dev_real.join("gpu_busy_percent"), "42\n");
        fs::create_dir_all(&amd).expect("mkdir amd");
        std::os::unix::fs::symlink(&dev_real, amd.join("device")).expect("symlink device");
        write_file(&amd.join("name"), "amdgpu\n");
        write_file(&amd.join("temp2_input"), "51000\n");
        write_file(&amd.join("temp2_label"), "junction\n");
        write_file(&amd.join("temp1_input"), "43000\n");
        write_file(&amd.join("temp1_label"), "edge\n");
        write_file(&amd.join("freq1_input"), "1000000000\n");
        write_file(&amd.join("freq1_label"), "sclk\n");
        write_file(&amd.join("power1_average"), "38500000\n");
        write_file(&amd.join("power1_input"), "63000000\n");
        write_file(&amd.join("power1_label"), "PPT\n");

        // Mesmo que o diretório seja hwmon5, descobre por name.
        let sensors = discover_amdgpu(&root);
        let mut scratch = [0u8; SCRATCH_SMALL];
        assert_eq!(sensors.temp.and_then(|s| s.read_u64(&mut scratch)), Some(43000));
        assert_eq!(sensors.freq.and_then(|s| s.read_u64(&mut scratch)), Some(1_000_000_000));
        assert_eq!(sensors.power_ppt.and_then(|s| s.read_u64(&mut scratch)), Some(38_500_000));
        assert_eq!(sensors.busy.and_then(|s| s.read_u64(&mut scratch)), Some(42));

        fs::remove_dir_all(&root).ok();
    }
}
