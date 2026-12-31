//! Protocolo HID do DeepCool CH270 (`3633:0016`, família CH Series Gen 2).
//!
//! Report ID `0x10` (16) em `D0`, payload de 63 bytes nos bytes `D1..=D63`
//! (usamos `D1..=D41` e zeramos `D42..=D63`), endpoint Interrupt OUT de 64 bytes.

use std::time::Duration;

pub const REPORT_LEN: usize = 64;

const REPORT_ID: u8 = 16;
const HEADER: [u8; 5] = [104, 1, 6, 35, 1];
const TERMINATION: u8 = 22;
const MAX_TEMP_C: f32 = 150.0;

/// Página lógica enviada em `D6`. Só os campos visíveis da página ativa são preenchidos;
/// os demais slots variáveis ficam zerados para que o dirty-check (`D40` checksum)
/// só reaja a mudanças realmente exibidas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    /// `D6 = 2` — `CPU | TEMP. | POWER | USAGE | FREQ.`
    CpuFreq,
    /// `D6 = 3` — `CPU | TEMP. | POWER | USAGE | FAN`
    CpuFan,
    /// `D6 = 4` — `GPU | TEMP. | POWER | USAGE | FREQ.`
    Gpu,
    /// `D6 = 5` — `PSU | TEMP. | POWER | USAGE | FAN` (reutilizada na BC-250 para VRM + rail + GDDR6% + FAN)
    VrmPsu,
}

impl Page {
    pub const fn code(self) -> u8 {
        match self {
            Self::CpuFreq => 2,
            Self::CpuFan => 3,
            Self::Gpu => 4,
            Self::VrmPsu => 5,
        }
    }
}

/// Rotação padrão da BC-250: CPU -> GPU -> VRM/RAM/FAN.
pub const AUTO_PAGES: [Page; 3] = [Page::CpuFreq, Page::Gpu, Page::VrmPsu];

/// Rotaciona páginas do modo `auto` em O(1) por chamada (sem loops dependentes de sleep/suspend).
pub struct AutoRotator {
    index: usize,
}

impl AutoRotator {
    pub const fn new() -> Self {
        Self { index: 0 }
    }

    pub fn current(&self) -> Page {
        AUTO_PAGES[self.index % AUTO_PAGES.len()]
    }

    /// Avança dado o tempo decorrido desde a última troca de página.
    /// Retorna `(página_atual, resto_de_tempo_acumulado)` preservando a fase da rotação.
    pub fn advance(&mut self, elapsed: Duration, interval: Duration) -> (Page, Duration) {
        if interval.is_zero() {
            return (self.current(), Duration::ZERO);
        }
        let step_ms = u64::try_from(interval.as_millis()).unwrap_or(u64::MAX).max(1);
        let elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        let steps = elapsed_ms / step_ms;
        if steps > 0 {
            let len = u64::try_from(AUTO_PAGES.len()).unwrap_or(3);
            let step_u64 = steps % len;
            let idx = u64::try_from(self.index % AUTO_PAGES.len()).unwrap_or(0);
            self.index = usize::try_from((idx + step_u64) % len).unwrap_or(0);
        }
        let rem_ms = elapsed_ms % step_ms;
        (self.current(), Duration::from_millis(rem_ms))
    }
}

/// Telemetria agregada do ciclo. Tipos inteiros para potências, clocks, uso e RPM;
/// temperaturas em °C (a conversão para °F acontece só na serialização).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Metrics {
    pub cpu_temp_c: f32,
    pub cpu_power_w: u32,
    pub cpu_usage: u8,
    pub cpu_freq_mhz: u32,
    pub gpu_temp_c: f32,
    pub gpu_power_w: u32,
    pub gpu_usage: u8,
    pub gpu_freq_mhz: u32,
    pub vrm_temp_c: f32,
    pub vrm_power_w: u32,
    pub ram_usage: u8,
    pub fan_rpm: u32,
}

fn clean_temp_c(t: f32) -> f32 {
    if t.is_finite() && (0.0..=MAX_TEMP_C).contains(&t) {
        if t == 0.0 {
            0.0
        } else {
            t
        }
    } else {
        0.0
    }
}

fn temp_for_display(t_c: f32, fahrenheit: bool) -> f32 {
    let c = clean_temp_c(t_c);
    if fahrenheit {
        c * 1.8 + 32.0
    } else {
        c
    }
}

fn put_u16(data: &mut [u8; REPORT_LEN], offset: usize, value: u32) {
    let clamped = u16::try_from(value).unwrap_or(u16::MAX);
    let bytes = clamped.to_be_bytes();
    if let Some(slot) = data.get_mut(offset..offset + 2) {
        slot.copy_from_slice(&bytes);
    }
}

fn put_f32(data: &mut [u8; REPORT_LEN], offset: usize, value: f32) {
    if let Some(slot) = data.get_mut(offset..offset + 4) {
        slot.copy_from_slice(&value.to_be_bytes());
    }
}

/// Soma `D1..=D39` módulo 256 (`wrapping_add` em `u8` é exatamente `sum % 256`).
pub fn checksum(data: &[u8; REPORT_LEN]) -> u8 {
    data.get(1..=39)
        .unwrap_or(&[])
        .iter()
        .fold(0u8, |acc, &b| acc.wrapping_add(b))
}

pub fn build_packet(page: Page, m: &Metrics, fahrenheit: bool) -> [u8; REPORT_LEN] {
    let mut data = [0u8; REPORT_LEN];
    data[0] = REPORT_ID;
    data[1..6].copy_from_slice(&HEADER);
    data[6] = page.code();
    data[9] = u8::from(fahrenheit);

    match page {
        Page::CpuFreq => {
            put_u16(&mut data, 7, m.cpu_power_w);
            put_f32(&mut data, 10, temp_for_display(m.cpu_temp_c, fahrenheit));
            data[14] = m.cpu_usage.min(100);
            put_u16(&mut data, 15, m.cpu_freq_mhz);
        }
        Page::CpuFan => {
            put_u16(&mut data, 7, m.cpu_power_w);
            put_f32(&mut data, 10, temp_for_display(m.cpu_temp_c, fahrenheit));
            data[14] = m.cpu_usage.min(100);
            // Em D6=3 o 5º campo exibe FAN (D17..D18); D15..D16 (FREQ) permanece zero.
            put_u16(&mut data, 17, m.fan_rpm);
        }
        Page::Gpu => {
            put_u16(&mut data, 19, m.gpu_power_w);
            put_f32(&mut data, 21, temp_for_display(m.gpu_temp_c, fahrenheit));
            data[25] = m.gpu_usage.min(100);
            put_u16(&mut data, 26, m.gpu_freq_mhz);
        }
        Page::VrmPsu => {
            // Layout D6=5 (PSU | TEMP. | POWER | USAGE | FAN):
            // POWER = D28..D29 (u16 BE), TEMP. = D30..D33 (f32 BE), USAGE = D34 (u8), FAN = D37..D38 (u16 BE).
            // D35..D36 (segundo POWER, exclusivo de D6=6) fica zerado.
            put_u16(&mut data, 28, m.vrm_power_w);
            put_f32(&mut data, 30, temp_for_display(m.vrm_temp_c, fahrenheit));
            data[34] = m.ram_usage.min(100);
            put_u16(&mut data, 37, m.fan_rpm);
        }
    }

    data[40] = checksum(&data);
    data[41] = TERMINATION;
    data
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_metrics() -> Metrics {
        Metrics {
            cpu_temp_c: 45.25,
            cpu_power_w: 65,
            cpu_usage: 37,
            cpu_freq_mhz: 3842,
            gpu_temp_c: 52.5,
            gpu_power_w: 91,
            gpu_usage: 73,
            gpu_freq_mhz: 2230,
            vrm_temp_c: 49.75,
            vrm_power_w: 14,
            ram_usage: 42,
            fan_rpm: 1305,
        }
    }

    fn assert_common(data: &[u8; REPORT_LEN], page_code: u8, unit: u8) {
        assert_eq!(data.len(), 64);
        assert_eq!(data[0], 16);
        assert_eq!(&data[1..6], &[104, 1, 6, 35, 1]);
        assert_eq!(data[6], page_code);
        assert_eq!(data[9], unit);
        assert_eq!(data[40], checksum(data));
        assert_eq!(data[41], 22);
        assert!(data[42..].iter().all(|&b| b == 0));
    }

    #[test]
    fn cpu_freq_page_layout_is_exact() {
        let data = build_packet(Page::CpuFreq, &sample_metrics(), false);
        assert_common(&data, 2, 0);
        assert_eq!(&data[7..9], &65u16.to_be_bytes());
        assert_eq!(&data[10..14], &45.25f32.to_be_bytes());
        assert_eq!(data[14], 37);
        assert_eq!(&data[15..17], &3842u16.to_be_bytes());
        assert!(data[17..40].iter().all(|&b| b == 0));
    }

    #[test]
    fn cpu_fan_page_fills_rpm_not_zero_and_clears_freq() {
        let data = build_packet(Page::CpuFan, &sample_metrics(), false);
        assert_common(&data, 3, 0);
        assert_eq!(&data[7..9], &65u16.to_be_bytes());
        assert_eq!(&data[10..14], &45.25f32.to_be_bytes());
        assert_eq!(data[14], 37);
        assert_eq!(&data[15..17], &[0, 0]);
        assert_eq!(&data[17..19], &1305u16.to_be_bytes());
        assert!(data[19..40].iter().all(|&b| b == 0));
    }

    #[test]
    fn gpu_page_layout_is_exact_and_isolated() {
        let data = build_packet(Page::Gpu, &sample_metrics(), false);
        assert_common(&data, 4, 0);
        assert!(data[7..19].iter().all(|&b| b == 0));
        assert_eq!(&data[19..21], &91u16.to_be_bytes());
        assert_eq!(&data[21..25], &52.5f32.to_be_bytes());
        assert_eq!(data[25], 73);
        assert_eq!(&data[26..28], &2230u16.to_be_bytes());
        assert!(data[28..40].iter().all(|&b| b == 0));
    }

    #[test]
    fn vrm_psu_page_uses_psu_fan_offsets() {
        let data = build_packet(Page::VrmPsu, &sample_metrics(), false);
        assert_common(&data, 5, 0);
        assert!(data[7..28].iter().all(|&b| b == 0));
        assert_eq!(&data[28..30], &14u16.to_be_bytes());
        assert_eq!(&data[30..34], &49.75f32.to_be_bytes());
        assert_eq!(data[34], 42);
        // D35..D36 (POWER secundário de D6=6) deve ser zero no modo D6=5.
        assert_eq!(&data[35..37], &[0, 0]);
        assert_eq!(&data[37..39], &1305u16.to_be_bytes());
        assert_eq!(data[39], 0);
    }

    #[test]
    fn dirty_check_only_reacts_to_visible_fields() {
        let mut m1 = sample_metrics();
        let mut m2 = m1;

        // Mudanças de GPU, VRM, RAM e fan não alteram um pacote da página CPU Freq.
        m2.gpu_temp_c = 88.0;
        m2.gpu_power_w = 150;
        m2.gpu_usage = 99;
        m2.gpu_freq_mhz = 3000;
        m2.vrm_temp_c = 100.0;
        m2.vrm_power_w = 250;
        m2.ram_usage = 99;
        m2.fan_rpm = 9999;
        assert_eq!(build_packet(Page::CpuFreq, &m1, false), build_packet(Page::CpuFreq, &m2, false));
        assert_ne!(build_packet(Page::CpuFan, &m1, false), build_packet(Page::CpuFan, &m2, false));

        // Mudanças de CPU não alteram o pacote da página GPU.
        m1 = m2;
        m2.cpu_temp_c = 99.0;
        m2.cpu_power_w = 120;
        m2.cpu_usage = 100;
        m2.cpu_freq_mhz = 5000;
        assert_eq!(build_packet(Page::Gpu, &m1, false), build_packet(Page::Gpu, &m2, false));

        // Mudança na temperatura exibida altera o pacote (e o checksum junto).
        m1 = sample_metrics();
        m2 = m1;
        m2.vrm_temp_c += 1.0;
        assert_ne!(build_packet(Page::VrmPsu, &m1, false), build_packet(Page::VrmPsu, &m2, false));

        // Trocar de página muda D6 e portanto o pacote inteiro.
        assert_ne!(build_packet(Page::CpuFreq, &m1, false), build_packet(Page::Gpu, &m1, false));
    }

    #[test]
    fn checksum_matches_u32_sum_modulo_256() {
        for &temp in &[0.0f32, 50.0, 127.0, 150.0] {
            let mut m = sample_metrics();
            m.cpu_temp_c = temp;
            m.cpu_power_w = 65535;
            let data = build_packet(Page::CpuFreq, &m, false);
            let expected = data[1..=39].iter().map(|&b| u32::from(b)).sum::<u32>() % 256;
            assert_eq!(u32::from(data[40]), expected);
        }
    }

    #[test]
    fn fahrenheit_sets_unit_and_converts_temperatures() {
        let data = build_packet(Page::VrmPsu, &sample_metrics(), true);
        assert_eq!(data[9], 1);
        let expected_f = 49.75f32 * 1.8 + 32.0;
        assert_eq!(&data[30..34], &expected_f.to_be_bytes());
        // CPU/GPU temp não preenchida nesta página
        assert_eq!(&data[10..14], &[0, 0, 0, 0]);
    }

    #[test]
    fn hostile_values_never_produce_nan_or_overflow() {
        let hostile = [
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            -10.0,
            -0.0,
            999.0,
            0.0,
            150.0,
        ];
        for &t in &hostile {
            let m = Metrics {
                cpu_temp_c: t,
                gpu_temp_c: t,
                vrm_temp_c: t,
                cpu_usage: u8::MAX,
                gpu_usage: 200,
                ram_usage: 101,
                cpu_power_w: u32::MAX,
                gpu_power_w: u32::MAX,
                vrm_power_w: u32::MAX,
                cpu_freq_mhz: u32::MAX,
                gpu_freq_mhz: u32::MAX,
                fan_rpm: u32::MAX,
            };
            for page in [Page::CpuFreq, Page::CpuFan, Page::Gpu, Page::VrmPsu] {
                for &f in &[false, true] {
                    let data = build_packet(page, &m, f);
                    assert!(data[14] <= 100);
                    assert!(data[25] <= 100);
                    assert!(data[34] <= 100);
                    let t10 = f32::from_be_bytes([data[10], data[11], data[12], data[13]]);
                    let t21 = f32::from_be_bytes([data[21], data[22], data[23], data[24]]);
                    let t30 = f32::from_be_bytes([data[30], data[31], data[32], data[33]]);
                    assert!(t10.is_finite() && t21.is_finite() && t30.is_finite());
                    assert!((0.0..=302.0).contains(&t10) && (0.0..=302.0).contains(&t21));
                }
            }
        }
    }

    #[test]
    fn negative_zero_serializes_as_positive_zero() {
        let m = Metrics {
            cpu_temp_c: -0.0,
            ..Metrics::default()
        };
        let data = build_packet(Page::CpuFreq, &m, false);
        assert_eq!(&data[10..14], &0.0f32.to_be_bytes());
    }

    #[test]
    fn auto_rotator_cycles_cpu_gpu_vrm_without_drift_or_panic() {
        let mut r = AutoRotator::new();
        assert_eq!(r.current(), Page::CpuFreq);

        // Avanço parcial acumula resto: 3s + 3s com intervalo 5s -> troca após o segundo.
        let (p, rem) = r.advance(Duration::from_secs(3), Duration::from_secs(5));
        assert_eq!(p, Page::CpuFreq);
        assert_eq!(rem, Duration::from_secs(3));
        let (p, rem) = r.advance(rem + Duration::from_secs(3), Duration::from_secs(5));
        assert_eq!(p, Page::Gpu);
        assert_eq!(rem, Duration::from_secs(1));

        // Pulo enorme (ex.: sistema suspenso por horas): calcula módulo em O(1) sem loop.
        let (p, rem) = r.advance(Duration::from_secs(1000), Duration::from_secs(5));
        assert_eq!(rem, Duration::from_secs(0)); // 1000 é múltiplo de 5
        assert!([Page::CpuFreq, Page::Gpu, Page::VrmPsu].contains(&p));

        // Intervalo zero nunca divide por zero nem entra em loop.
        let (p_zero, rem_zero) = r.advance(Duration::from_secs(10), Duration::ZERO);
        assert_eq!(p_zero, r.current());
        assert_eq!(rem_zero, Duration::ZERO);
    }
}
