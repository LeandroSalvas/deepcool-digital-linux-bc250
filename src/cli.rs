//! Parser de linha de comando minimalista, sem dependências e sem `panic`.

use std::fmt;
use std::time::Duration;

use crate::protocol::Page;

pub const HELP_TEXT: &str = "\
deepcool-digital-linux — DeepCool CH270 (3633:0016) dedicado para AMD BC-250

USAGE:
    deepcool-digital-linux [OPÇÕES]

OPÇÕES:
    -m, --mode <MODO>           Modo de exibição:
                                auto (padrão: cicla CPU -> GPU -> VRM/RAM)
                                cpu | cpu_freq (página CPU FREQ)
                                cpu_fan        (página CPU FAN com RPM real)
                                gpu            (página GPU)
                                psu | vrm      (página VRM + potência rail + GDDR6% + FAN)
    -u, --update <MS>           Intervalo de atualização dos sensores (100..=5000 ms, padrão 1000)
        --page-interval <SEG>   Segundos por página no modo auto (1..=3600, padrão 5)
        --keepalive <SEG>       Reenvio periódico do mesmo pacote (0..=3600 s, padrão 5; 0 = só mudança)
    -f, --fahrenheit            Exibe temperaturas em °F em vez de °C
        --fan <LABEL>           Prioriza fan cujo label contenha <LABEL> (ex.: \"Pump Fan\", \"CPU Fan\")
    -h, --help                  Mostra esta ajuda
    -V, --version               Mostra a versão e sai
";

pub const VERSION_TEXT: &str = concat!("deepcool-digital-linux ", env!("CARGO_PKG_VERSION"), "\n");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Auto,
    Cpu,
    CpuFan,
    Gpu,
    Psu,
}

impl Mode {
    fn from_symbol(s: &str) -> Option<Self> {
        match s {
            "auto" => Some(Self::Auto),
            "cpu" | "cpu_freq" => Some(Self::Cpu),
            "cpu_fan" => Some(Self::CpuFan),
            "gpu" => Some(Self::Gpu),
            "psu" | "vrm" => Some(Self::Psu),
            _ => None,
        }
    }

    /// Página fixa do modo (`None` para `Auto`).
    pub const fn fixed_page(self) -> Option<Page> {
        match self {
            Self::Auto => None,
            Self::Cpu => Some(Page::CpuFreq),
            Self::CpuFan => Some(Page::CpuFan),
            Self::Gpu => Some(Page::Gpu),
            Self::Psu => Some(Page::VrmPsu),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub mode: Mode,
    pub update: Duration,
    pub page_interval: Duration,
    pub keepalive: Duration,
    pub fahrenheit: bool,
    pub fan_label: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mode: Mode::Auto,
            update: Duration::from_millis(1000),
            page_interval: Duration::from_secs(5),
            keepalive: Duration::from_secs(5),
            fahrenheit: false,
            fan_label: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliError {
    Help,
    Version,
    Invalid(String),
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Help => f.write_str(HELP_TEXT),
            Self::Version => f.write_str(VERSION_TEXT),
            Self::Invalid(msg) => write!(f, "{msg}\n\n{HELP_TEXT}"),
        }
    }
}

fn parse_bounded_u64(value: &str, min: u64, max: u64, flag: &str) -> Result<u64, CliError> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(CliError::Invalid(format!("{flag}: valor inválido '{value}'")));
    }
    match value.parse::<u64>() {
        Ok(v) if (min..=max).contains(&v) => Ok(v),
        _ => Err(CliError::Invalid(format!(
            "{flag}: valor '{value}' fora da faixa permitida ({min}..={max})"
        ))),
    }
}

pub fn parse_from<I>(args: I) -> Result<Config, CliError>
where
    I: IntoIterator,
    I::Item: AsRef<str>,
{
    let mut cfg = Config::default();
    let mut it = args.into_iter();

    while let Some(arg) = it.next() {
        let a = arg.as_ref();
        match a {
            "-h" | "--help" => return Err(CliError::Help),
            "-V" | "--version" => return Err(CliError::Version),
            "-m" | "--mode" => {
                let val = it
                    .next()
                    .ok_or_else(|| CliError::Invalid(format!("{a} requer um valor")))?;
                let v = val.as_ref();
                cfg.mode = Mode::from_symbol(v).ok_or_else(|| CliError::Invalid(format!("modo desconhecido '{v}'")))?;
            }
            "-u" | "--update" => {
                let val = it
                    .next()
                    .ok_or_else(|| CliError::Invalid(format!("{a} requer um valor")))?;
                let ms = parse_bounded_u64(val.as_ref(), 100, 5000, a)?;
                cfg.update = Duration::from_millis(ms);
            }
            "--page-interval" => {
                let val = it
                    .next()
                    .ok_or_else(|| CliError::Invalid(format!("{a} requer um valor")))?;
                let secs = parse_bounded_u64(val.as_ref(), 1, 3600, a)?;
                cfg.page_interval = Duration::from_secs(secs);
            }
            "--keepalive" => {
                let val = it
                    .next()
                    .ok_or_else(|| CliError::Invalid(format!("{a} requer um valor")))?;
                let secs = parse_bounded_u64(val.as_ref(), 0, 3600, a)?;
                cfg.keepalive = Duration::from_secs(secs);
            }
            "-f" | "--fahrenheit" => cfg.fahrenheit = true,
            "--fan" => {
                let val = it
                    .next()
                    .ok_or_else(|| CliError::Invalid(format!("{a} requer um valor")))?;
                let v = val.as_ref().trim();
                if v.is_empty() {
                    return Err(CliError::Invalid("--fan requer um label não vazio".to_string()));
                }
                cfg.fan_label = Some(v.to_string());
            }
            other => return Err(CliError::Invalid(format!("argumento desconhecido '{other}'"))),
        }
    }

    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_auto_1000ms_5s_pages_5s_keepalive_celsius() {
        let cfg = parse_from(std::iter::empty::<&str>()).expect("default args must parse");
        assert_eq!(cfg.mode, Mode::Auto);
        assert_eq!(cfg.update, Duration::from_millis(1000));
        assert_eq!(cfg.page_interval, Duration::from_secs(5));
        assert_eq!(cfg.keepalive, Duration::from_secs(5));
        assert!(!cfg.fahrenheit);
        assert_eq!(cfg.fan_label, None);
    }

    #[test]
    fn all_modes_and_aliases_parse() {
        let cases = [
            ("auto", Mode::Auto),
            ("cpu", Mode::Cpu),
            ("cpu_freq", Mode::Cpu),
            ("cpu_fan", Mode::CpuFan),
            ("gpu", Mode::Gpu),
            ("psu", Mode::Psu),
            ("vrm", Mode::Psu),
        ];
        for (sym, expected) in cases {
            let cfg = parse_from(["-m", sym]).expect("mode must parse");
            assert_eq!(cfg.mode, expected);
            assert_eq!(cfg.mode.fixed_page().is_none(), expected == Mode::Auto);
        }
        assert_eq!(crate::protocol::AUTO_PAGES, [Page::CpuFreq, Page::Gpu, Page::VrmPsu]);
    }

    #[test]
    fn rejects_unknown_modes() {
        assert!(parse_from(["-m", "nvme"]).is_err());
        assert!(parse_from(["-m", ""]).is_err());
        assert!(parse_from(["-m", "GPU"]).is_err());
    }

    #[test]
    fn update_interval_bounds_are_enforced() {
        assert!(parse_from(["-u", "99"]).is_err());
        assert!(parse_from(["-u", "5001"]).is_err());
        assert_eq!(parse_from(["-u", "100"]).map(|c| c.update), Ok(Duration::from_millis(100)));
        assert_eq!(
            parse_from(["--update", "5000"]).map(|c| c.update),
            Ok(Duration::from_millis(5000))
        );
    }

    #[test]
    fn rejects_negative_plus_overflow_and_non_numeric_numbers() {
        for bad in ["-1", "+100", " 100", "100 ", "abc", "", "1.5", "18446744073709551616"] {
            assert!(parse_from(["-u", bad]).is_err(), "should reject {bad:?}");
            assert!(parse_from(["--keepalive", bad]).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn keepalive_zero_disables_and_bounds_checked() {
        let cfg = parse_from(["--keepalive", "0"]).expect("0 is allowed");
        assert_eq!(cfg.keepalive, Duration::ZERO);
        assert!(parse_from(["--keepalive", "3601"]).is_err());
        assert_eq!(
            parse_from(["--page-interval", "10"]).map(|c| c.page_interval),
            Ok(Duration::from_secs(10))
        );
        assert!(parse_from(["--page-interval", "0"]).is_err());
    }

    #[test]
    fn missing_values_and_unknown_flags_fail_cleanly() {
        for bad in [
            vec!["-m"],
            vec!["-u"],
            vec!["--page-interval"],
            vec!["--keepalive"],
            vec!["--fan"],
            vec!["--pid", "22"],
            vec!["--gpuid", "amd:1"],
            vec!["foo"],
        ] {
            assert!(matches!(parse_from(bad), Err(CliError::Invalid(_))));
        }
    }

    #[test]
    fn help_flag_returns_help_variant() {
        assert_eq!(parse_from(["-h"]), Err(CliError::Help));
        assert_eq!(parse_from(["--help"]), Err(CliError::Help));
        assert_eq!(parse_from(["-m", "gpu", "--help"]), Err(CliError::Help));
    }

    #[test]
    fn version_flag_returns_version_variant() {
        assert_eq!(parse_from(["-V"]), Err(CliError::Version));
        assert_eq!(parse_from(["--version"]), Err(CliError::Version));
        assert_eq!(parse_from(["-m", "gpu", "-V"]), Err(CliError::Version));
        assert_eq!(VERSION_TEXT, format!("deepcool-digital-linux {}\n", env!("CARGO_PKG_VERSION")));
        assert_eq!(format!("{}", CliError::Version), VERSION_TEXT);
    }

    #[test]
    fn combined_flags_parse_together() {
        let cfg = parse_from([
            "-m",
            "cpu_fan",
            "-u",
            "500",
            "--page-interval",
            "3",
            "--keepalive",
            "0",
            "-f",
            "--fan",
            "Pump Fan",
        ])
        .expect("combined args must parse");
        assert_eq!(cfg.mode, Mode::CpuFan);
        assert_eq!(cfg.update, Duration::from_millis(500));
        assert_eq!(cfg.page_interval, Duration::from_secs(3));
        assert_eq!(cfg.keepalive, Duration::ZERO);
        assert!(cfg.fahrenheit);
        assert_eq!(cfg.fan_label.as_deref(), Some("Pump Fan"));
    }

    #[test]
    fn fan_label_whitespace_only_rejected() {
        assert!(parse_from(["--fan", "   "]).is_err());
    }
}
