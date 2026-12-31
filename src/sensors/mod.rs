//! Hub de telemetria rápida da AMD BC-250 (loop principal sem alocações).

pub mod hwmon;
pub mod io;
pub mod vrm;

use std::fs::File;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::protocol::Metrics;

use self::hwmon::{
    discover_amdgpu, discover_cpu_freq_policies, discover_fan, open_k10temp_temp, AmdGpuSensors, FileSensor,
    CPUFREQ_ROOT, HWMON_ROOT,
};
use self::io::{
    cpu_usage_percent, hz_to_mhz_checked, khz_to_mhz_checked, mc_to_celsius_checked, parse_cpu_stat,
    parse_meminfo_used_percent, pread_slice, uw_to_watts_checked, SCRATCH_MEMINFO, SCRATCH_SMALL, SCRATCH_STAT,
};
use self::vrm::VrmShared;

const MAX_CONSECUTIVE_FAILURES: u32 = 5;
const REDISCOVER_COOLDOWN: Duration = Duration::from_secs(5);

pub struct SensorHub {
    hwmon_root: PathBuf,
    cpufreq_root: PathBuf,
    stat_path: PathBuf,
    meminfo_path: PathBuf,
    fan_label: Option<String>,

    k10temp: Option<FileSensor>,
    gpu: AmdGpuSensors,
    fan: Option<FileSensor>,
    cpu_freq_policies: Vec<FileSensor>,
    stat_file: Option<File>,
    meminfo_file: Option<File>,

    cpu_stat_prev: Option<(u64, u64)>,
    failures: u32,
    last_rediscover: Instant,
    last: Metrics,
}

impl SensorHub {
    pub fn new(fan_label: Option<String>) -> Self {
        Self::with_roots(
            PathBuf::from(HWMON_ROOT),
            PathBuf::from(CPUFREQ_ROOT),
            PathBuf::from("/proc/stat"),
            PathBuf::from("/proc/meminfo"),
            fan_label,
        )
    }

    pub fn with_roots(
        hwmon_root: PathBuf,
        cpufreq_root: PathBuf,
        stat_path: PathBuf,
        meminfo_path: PathBuf,
        fan_label: Option<String>,
    ) -> Self {
        let mut hub = Self {
            hwmon_root,
            cpufreq_root,
            stat_path,
            meminfo_path,
            fan_label,
            k10temp: None,
            gpu: AmdGpuSensors {
                temp: None,
                freq: None,
                power_ppt: None,
                busy: None,
            },
            fan: None,
            cpu_freq_policies: Vec::new(),
            stat_file: None,
            meminfo_file: None,
            cpu_stat_prev: None,
            failures: 0,
            last_rediscover: Instant::now(),
            last: Metrics::default(),
        };
        hub.rediscover();
        hub
    }

    /// Reabre todos os descritores e re-resolve `hwmonN` por `name` (fecha os FDs antigos via RAII).
    pub fn rediscover(&mut self) {
        self.k10temp = open_k10temp_temp(&self.hwmon_root);
        self.gpu = discover_amdgpu(&self.hwmon_root);
        self.fan = discover_fan(&self.hwmon_root, self.fan_label.as_deref());
        self.cpu_freq_policies = discover_cpu_freq_policies(&self.cpufreq_root);
        self.stat_file = File::open(&self.stat_path).ok();
        self.meminfo_file = File::open(&self.meminfo_path).ok();
        self.cpu_stat_prev = None;
        self.failures = 0;
        self.last_rediscover = Instant::now();
    }

    /// Aquece baselines (como delta de `/proc/stat`) antes do primeiro pacote visível.
    pub fn prime(&mut self, vrm: &VrmShared) {
        self.last = self.sample(vrm);
    }

    pub fn sample(&mut self, vrm: &VrmShared) -> Metrics {
        let mut small = [0u8; SCRATCH_SMALL];
        let mut stat_buf = [0u8; SCRATCH_STAT];
        let mut mem_buf = [0u8; SCRATCH_MEMINFO];
        let mut cycle_failed = false;

        // Temperatura APU/CPU: k10temp Tctl (m°C).
        match self
            .k10temp
            .as_ref()
            .and_then(|s| s.read_i64(&mut small))
            .and_then(|mc| mc_to_celsius_checked(mc, -20_000, 125_000))
        {
            Some(t) => self.last.cpu_temp_c = t,
            None => cycle_failed = true,
        }

        // Potência do pacote APU/SoC: amdgpu power1_average (PPT média em µW).
        match self
            .gpu
            .power_ppt
            .as_ref()
            .and_then(|s| s.read_u64(&mut small))
            .and_then(|uw| uw_to_watts_checked(uw, 500))
        {
            Some(w) => self.last.cpu_power_w = w,
            None => cycle_failed = true,
        }

        // Uso de CPU (%): delta de jiffies de /proc/stat.
        match self
            .stat_file
            .as_ref()
            .and_then(|f| pread_slice(f, &mut stat_buf).ok())
            .and_then(parse_cpu_stat)
        {
            Some(cur) => {
                if let Some(prev) = self.cpu_stat_prev {
                    if let Some(pct) = cpu_usage_percent(prev, cur) {
                        self.last.cpu_usage = pct;
                    }
                }
                self.cpu_stat_prev = Some(cur);
            }
            None => {
                self.cpu_stat_prev = None;
                cycle_failed = true;
            }
        }

        // Clock CPU: máximo entre policies (cpuinfo_avg_freq em kHz, reflete boost real do SMU).
        let mut max_cpu_mhz = 0u32;
        let mut any_policy_ok = false;
        for policy in &self.cpu_freq_policies {
            if let Some(khz) = policy.read_u64(&mut small) {
                if let Some(mhz) = khz_to_mhz_checked(khz, 10_000) {
                    any_policy_ok = true;
                    if mhz > max_cpu_mhz {
                        max_cpu_mhz = mhz;
                    }
                }
            }
        }
        if any_policy_ok {
            self.last.cpu_freq_mhz = max_cpu_mhz;
        } else {
            cycle_failed = true;
        }

        // Temperatura GPU: amdgpu edge.
        match self
            .gpu
            .temp
            .as_ref()
            .and_then(|s| s.read_i64(&mut small))
            .and_then(|mc| mc_to_celsius_checked(mc, -20_000, 125_000))
        {
            Some(t) => self.last.gpu_temp_c = t,
            None => cycle_failed = true,
        }

        // Uso GPU (%): gpu_busy_percent. amdgpu às vezes reporta >100 transitoriamente (glitch de contador):
        // tratamos >100 como leitura inválida e mantemos o último valor válido.
        match self.gpu.busy.as_ref().and_then(|s| s.read_u64(&mut small)) {
            Some(v) if v <= 100 => {
                if let Ok(pct) = u8::try_from(v) {
                    self.last.gpu_usage = pct;
                }
            }
            _ => cycle_failed = true,
        }

        // Clock GPU: amdgpu freq1_input (Hz -> MHz).
        match self
            .gpu
            .freq
            .as_ref()
            .and_then(|s| s.read_u64(&mut small))
            .and_then(|hz| hz_to_mhz_checked(hz, 10_000))
        {
            Some(mhz) => self.last.gpu_freq_mhz = mhz,
            None => cycle_failed = true,
        }

        // GDDR6 unificada: % do pool usado via /proc/meminfo (MemTotal - MemAvailable).
        match self
            .meminfo_file
            .as_ref()
            .and_then(|f| pread_slice(f, &mut mem_buf).ok())
            .and_then(parse_meminfo_used_percent)
        {
            Some(pct) => self.last.ram_usage = pct,
            None => cycle_failed = true,
        }

        // Fan RPM (nct6686, canal selecionado por label). RPM=0 lido com sucesso é valor real.
        match self
            .fan
            .as_ref()
            .and_then(|s| s.read_u64(&mut small))
            .filter(|&rpm| rpm <= 20_000)
            .and_then(|rpm| u32::try_from(rpm).ok())
        {
            Some(rpm) => self.last.fan_rpm = rpm,
            None => cycle_failed = true,
        }

        // VRM e rail GPU alimentados pelo worker lento (sem bloquear este loop em I²C).
        if let Some(vrm_t) = vrm.best_temp_c() {
            self.last.vrm_temp_c = vrm_t;
        }
        if let Some(rail_w) = vrm.gpu_rail_power_w() {
            self.last.gpu_power_w = rail_w;
            self.last.vrm_power_w = rail_w;
        }

        if cycle_failed {
            self.failures = self.failures.saturating_add(1);
        } else {
            self.failures = 0;
        }

        if self.failures >= MAX_CONSECUTIVE_FAILURES && self.last_rediscover.elapsed() >= REDISCOVER_COOLDOWN {
            self.rediscover();
        }

        self.last
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::path::Path;
    use vrm::VrmShared;

    struct Fixture {
        root: PathBuf,
        hwmon: PathBuf,
        cpufreq: PathBuf,
        stat: PathBuf,
        meminfo: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "deepcool_hub_{}_{:?}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            fs::create_dir_all(&root).expect("mkdir fixture root");
            let hwmon = root.join("hwmon");
            let cpufreq = root.join("cpufreq");
            fs::create_dir_all(&hwmon).expect("mkdir hwmon");
            fs::create_dir_all(&cpufreq).expect("mkdir cpufreq");
            let stat = root.join("stat");
            let meminfo = root.join("meminfo");
            write_str(&stat, "cpu  1000 0 1000 8000 0 0 0 0 0 0\n");
            write_str(
                &meminfo,
                "MemTotal:       16000000 kB\nMemFree:         2000000 kB\nMemAvailable:   12000000 kB\n",
            );
            Self {
                root,
                hwmon,
                cpufreq,
                stat,
                meminfo,
            }
        }

        fn build_hwmon_tree(&self) {
            // hwmon numerados "fora de ordem" de propósito: proibido assumir hwmon3/hwmon5.
            let k = self.hwmon.join("hwmon7");
            write_str(&k.join("name"), "k10temp\n");
            write_str(&k.join("temp1_input"), "44000\n");
            write_str(&k.join("temp1_label"), "Tctl\n");

            let amd = self.hwmon.join("hwmon2");
            let dev_real = self.root.join("pci_0000_01_00_0");
            write_str(&dev_real.join("gpu_busy_percent"), "55\n");
            fs::create_dir_all(&amd).expect("mkdir amd");
            std::os::unix::fs::symlink(&dev_real, amd.join("device")).expect("symlink");
            write_str(&amd.join("name"), "amdgpu\n");
            write_str(&amd.join("temp1_input"), "42000\n");
            write_str(&amd.join("temp1_label"), "edge\n");
            write_str(&amd.join("freq1_input"), "2230000000\n");
            write_str(&amd.join("freq1_label"), "sclk\n");
            write_str(&amd.join("power1_average"), "38515000\n");
            write_str(&amd.join("power1_label"), "PPT\n");

            let fan = self.hwmon.join("hwmon4");
            write_str(&fan.join("name"), "nct6686\n");
            write_str(&fan.join("fan1_input"), "0\n");
            write_str(&fan.join("fan1_label"), "CPU Fan\n");
            write_str(&fan.join("fan2_input"), "1305\n");
            write_str(&fan.join("fan2_label"), "Pump Fan\n");

            write_str(&self.hwmon.join("hwmon1/name"), "nvme\n");
            write_str(&self.hwmon.join("hwmon1/temp1_input"), "50000\n");
            write_str(&self.hwmon.join("hwmon8/name"), "hidpp_battery_0\n");

            write_str(&self.cpufreq.join("policy0/cpuinfo_avg_freq"), "3842000\n");
            write_str(&self.cpufreq.join("policy1/cpuinfo_avg_freq"), "2190000\n");
        }

        fn hub(&self, fan_label: Option<String>) -> SensorHub {
            SensorHub::with_roots(
                self.hwmon.clone(),
                self.cpufreq.clone(),
                self.stat.clone(),
                self.meminfo.clone(),
                fan_label,
            )
        }

        fn cleanup(self) {
            fs::remove_dir_all(&self.root).ok();
        }
    }

    use std::time::SystemTime;

    fn write_str(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("mkdir parent");
        }
        let mut f = File::create(path).expect("create fixture file");
        f.write_all(content.as_bytes()).expect("write fixture file");
    }

    #[test]
    fn maps_real_bc250_metrics_from_dynamic_hwmon_names() {
        let fx = Fixture::new();
        fx.build_hwmon_tree();
        let vrm = VrmShared::new();

        // Injeta amostras VRM válidas diretamente via simulação do worker:
        let mut hub = fx.hub(None);
        hub.prime(&vrm);
        let m = hub.sample(&vrm);

        assert_eq!(m.cpu_temp_c, 44.0);
        assert_eq!(m.cpu_power_w, 39); // 38.515 W arredondado
        assert_eq!(m.cpu_freq_mhz, 3842); // max policy (não 2190)
        assert_eq!(m.gpu_temp_c, 42.0);
        assert_eq!(m.gpu_usage, 55);
        assert_eq!(m.gpu_freq_mhz, 2230);
        assert_eq!(m.ram_usage, 25); // (16 - 12)/16 = 25%
        assert_eq!(m.fan_rpm, 1305); // Pump Fan escolhido pois CPU Fan = 0

        fx.cleanup();
    }

    #[test]
    fn explicit_fan_label_overrides_automatic_priority() {
        let fx = Fixture::new();
        fx.build_hwmon_tree();
        let vrm = VrmShared::new();
        let mut hub = fx.hub(Some("CPU Fan".to_string()));
        let m = hub.sample(&vrm);
        assert_eq!(m.fan_rpm, 0); // fan1 escolhido explicitamente e está a 0 RPM (leitura válida!)
        fx.cleanup();
    }

    #[test]
    fn cpu_usage_uses_real_delta_between_samples() {
        let fx = Fixture::new();
        fx.build_hwmon_tree();
        let vrm = VrmShared::new();
        let mut hub = fx.hub(None);
        hub.prime(&vrm); // baseline: total = 10000, idle = 8000

        // Novo total = 11000 (+1000), idle_all = 8300 (+300) -> uso = 70%
        write_str(&fx.stat, "cpu  1600 0 1100 8300 0 0 0 0 0 0\n");
        let m = hub.sample(&vrm);
        assert_eq!(m.cpu_usage, 70);

        // Contador regrediu (reset) -> mantém último valor válido (70) sem panic nem 255.
        write_str(&fx.stat, "cpu  100 0 100 800 0 0 0 0 0 0\n");
        let m2 = hub.sample(&vrm);
        assert_eq!(m2.cpu_usage, 70);

        fx.cleanup();
    }

    #[test]
    fn invalid_reads_keep_last_valid_but_real_zero_updates() {
        let fx = Fixture::new();
        fx.build_hwmon_tree();
        let vrm = VrmShared::new();
        let mut hub = fx.hub(None);
        hub.prime(&vrm);

        // Corrompe temperatura CPU, busy GPU (>100 glitch amdgpu) e RPM fan em texto inválido.
        write_str(&fx.hwmon.join("hwmon7/temp1_input"), "abc\n");
        write_str(&fx.root.join("pci_0000_01_00_0/gpu_busy_percent"), "255\n");
        write_str(&fx.hwmon.join("hwmon4/fan2_input"), "oops\n");

        let m = hub.sample(&vrm);
        assert_eq!(m.cpu_temp_c, 44.0);
        assert_eq!(m.gpu_usage, 55);
        assert_eq!(m.fan_rpm, 1305);

        // RPM = 0 legítimo (fan parou de verdade) deve atualizar para 0, não manter 1305.
        write_str(&fx.hwmon.join("hwmon4/fan2_input"), "0\n");
        let m2 = hub.sample(&vrm);
        assert_eq!(m2.fan_rpm, 0);

        fx.cleanup();
    }

    #[test]
    fn rediscovers_hwmon_after_persistent_failures_and_renumbering() {
        let fx = Fixture::new();
        fx.build_hwmon_tree();
        let vrm = VrmShared::new();
        let mut hub = fx.hub(None);
        hub.prime(&vrm);
        assert_eq!(hub.sample(&vrm).cpu_temp_c, 44.0);

        // Simula recarga de driver: conteúdo antigo corrompido no inode aberto e novo hwmon em hwmon33
        // com NOVO inode (unlink + create), forçando falha de leitura no File antigo.
        write_str(&fx.hwmon.join("hwmon7/temp1_input"), "bad\n");
        fs::rename(fx.hwmon.join("hwmon7"), fx.hwmon.join("hwmon33")).expect("rename hwmon");
        let new_temp = fx.hwmon.join("hwmon33/temp1_input");
        fs::remove_file(&new_temp).expect("unlink old inode");
        write_str(&new_temp, "47000\n");

        // 5 falhas seguidas atingem o limiar; cooldown simulado como expirado.
        hub.last_rediscover = Instant::now() - Duration::from_secs(10);
        for _ in 0..5 {
            let m = hub.sample(&vrm);
            assert_eq!(m.cpu_temp_c, 44.0, "mantém último valor válido durante falhas");
        }
        // Após re-descoberta no 5º ciclo, próxima leitura encontra hwmon33 com 47.0 °C.
        assert_eq!(hub.sample(&vrm).cpu_temp_c, 47.0);

        fx.cleanup();
    }
}
