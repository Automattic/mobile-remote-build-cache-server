//! Configuration from environment variables, parsed by hand.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

/// Access level of the anonymous (no credentials) client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    None,
    Read,
    ReadWrite,
}

/// Free space to keep on the volume.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FreeSpace {
    Bytes(u64),
    Percent(f64),
}

impl FreeSpace {
    /// Resolves to bytes given the volume's total size.
    pub fn resolve(&self, disk_total: u64) -> u64 {
        match *self {
            FreeSpace::Bytes(b) => b,
            FreeSpace::Percent(p) => (disk_total as f64 * p / 100.0) as u64,
        }
    }
}

const GIB: u64 = 1 << 30;
const MIB: u64 = 1 << 20;

// Fixed settings. They are not read from the environment: production has no
// reason to change them. They stay fields of `Config` only so tests can
// shorten timeouts and shrink limits.

/// A rejected upload up to this many times `CACHE_MAX_ARTIFACT_SIZE` is still
/// read and answered `200`; anything larger gets `413` and a closed connection.
pub const DISCARD_CEILING_FACTOR: u64 = 4;
/// Time between background eviction passes.
pub const EVICTION_INTERVAL: Duration = Duration::from_secs(60);
/// Size eviction stops at this fraction of `CACHE_MAX_SIZE`.
pub const EVICTION_LOW_WATERMARK: f64 = 0.98;
/// Minimum time between writing an entry's last-use time to its file.
pub const TOUCH_INTERVAL: Duration = Duration::from_secs(3600);
/// Concurrent connections on the cache listener; more wait in the backlog.
pub const MAX_CONNECTIONS: usize = 1024;
/// Time allowed to receive a request head.
pub const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest pause in a transfer or between requests. Must stay above the
/// load balancer's idle timeout (60 s on `gradle-public-cache`), or clients
/// see sporadic `502`.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(75);
/// Grace period for requests in flight on `SIGTERM`.
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);

const DEFAULT_MAX_ARTIFACT_SIZE: u64 = 100 * MIB;

#[derive(Clone, Debug)]
pub struct Config {
    pub listen: SocketAddr,
    pub admin_listen: Option<SocketAddr>,
    pub data_dir: PathBuf,
    pub max_size: Option<u64>,
    pub max_age: Option<Duration>,
    pub min_free_space: Option<FreeSpace>,
    pub max_artifact_size: u64,
    pub users_file: Option<PathBuf>,
    pub anonymous_access: Access,
    pub access_log: bool,
    /// `DISCARD_CEILING_FACTOR` times `max_artifact_size`.
    pub discard_ceiling: u64,
    /// See the constants of the same name.
    pub eviction_interval: Duration,
    pub eviction_low_watermark: f64,
    pub touch_interval: Duration,
    pub max_connections: usize,
    pub header_timeout: Duration,
    pub idle_timeout: Duration,
    pub shutdown_timeout: Duration,
    /// Sync uploads to disk before publishing them. Always on in production:
    /// entries are compressed archives, and a truncated one served after a
    /// crash fails a build instead of just missing. Tests turn it off for speed.
    pub fsync: bool,
}

/// Every variable the server reads. Anything else starting with `CACHE_` is a
/// startup error, so a typo, or a variable that is no longer supported,
/// cannot silently leave a limit unset.
pub const KNOWN_VARS: &[&str] = &[
    "CACHE_LISTEN",
    "CACHE_ADMIN_LISTEN",
    "CACHE_DATA_DIR",
    "CACHE_MAX_SIZE",
    "CACHE_MAX_AGE",
    "CACHE_MIN_FREE_SPACE",
    "CACHE_MAX_ARTIFACT_SIZE",
    "CACHE_USERS_FILE",
    "CACHE_ANONYMOUS_ACCESS",
    "CACHE_ACCESS_LOG",
];

impl Default for Config {
    fn default() -> Self {
        Config {
            listen: SocketAddr::from(([0, 0, 0, 0], 5071)),
            admin_listen: Some(SocketAddr::from(([0, 0, 0, 0], 9090))),
            data_dir: PathBuf::from("/data"),
            max_size: None,
            max_age: None,
            min_free_space: Some(FreeSpace::Bytes(GIB)),
            max_artifact_size: DEFAULT_MAX_ARTIFACT_SIZE,
            users_file: None,
            anonymous_access: Access::None,
            access_log: false,
            discard_ceiling: DEFAULT_MAX_ARTIFACT_SIZE * DISCARD_CEILING_FACTOR,
            eviction_interval: EVICTION_INTERVAL,
            eviction_low_watermark: EVICTION_LOW_WATERMARK,
            touch_interval: TOUCH_INTERVAL,
            max_connections: MAX_CONNECTIONS,
            header_timeout: HEADER_TIMEOUT,
            idle_timeout: IDLE_TIMEOUT,
            shutdown_timeout: SHUTDOWN_TIMEOUT,
            fsync: true,
        }
    }
}

impl Config {
    /// Reads the process environment.
    pub fn from_env() -> Result<Config, String> {
        for (name, _) in std::env::vars_os() {
            if let Some(name) = name.to_str()
                && name.starts_with("CACHE_")
                && !KNOWN_VARS.contains(&name)
            {
                return Err(format!("unknown configuration variable {name}"));
            }
        }
        Config::from_lookup(|name| std::env::var(name).ok())
    }

    /// Builds a configuration from any name-to-value lookup. A variable that
    /// is unset or empty takes its default, except where noted.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Config, String> {
        let raw = |name: &str| get(name).map(|v| v.trim().to_string());
        let var = |name: &str| raw(name).filter(|v| !v.is_empty());
        fn field<T>(name: &str, r: Result<T, String>) -> Result<T, String> {
            r.map_err(|e| format!("{name}: {e}"))
        }
        let mut c = Config::default();

        if let Some(v) = var("CACHE_LISTEN") {
            c.listen = field("CACHE_LISTEN", parse_addr(&v))?;
        }
        // An explicitly empty value disables the admin listener.
        match raw("CACHE_ADMIN_LISTEN") {
            Some(v) if v.is_empty() => c.admin_listen = None,
            Some(v) => c.admin_listen = Some(field("CACHE_ADMIN_LISTEN", parse_addr(&v))?),
            None => {}
        }
        if let Some(v) = var("CACHE_DATA_DIR") {
            c.data_dir = PathBuf::from(v);
        }
        if let Some(v) = var("CACHE_MAX_SIZE") {
            c.max_size = field("CACHE_MAX_SIZE", parse_optional(&v, parse_size))?;
            if c.max_size == Some(0) {
                return Err("CACHE_MAX_SIZE: must be greater than zero".into());
            }
        }
        if let Some(v) = var("CACHE_MAX_AGE") {
            c.max_age = field("CACHE_MAX_AGE", parse_optional(&v, parse_duration))?;
            if c.max_age == Some(Duration::ZERO) {
                return Err("CACHE_MAX_AGE: must be greater than zero".into());
            }
        }
        if let Some(v) = var("CACHE_MIN_FREE_SPACE") {
            c.min_free_space = field("CACHE_MIN_FREE_SPACE", parse_optional(&v, parse_free_space))?
                .filter(|f| !matches!(f, FreeSpace::Bytes(0)) && *f != FreeSpace::Percent(0.0));
        }
        if let Some(v) = var("CACHE_MAX_ARTIFACT_SIZE") {
            c.max_artifact_size = field("CACHE_MAX_ARTIFACT_SIZE", parse_size(&v))?;
            if c.max_artifact_size == 0 {
                return Err("CACHE_MAX_ARTIFACT_SIZE: must be greater than zero".into());
            }
        }
        c.discard_ceiling = c.max_artifact_size.saturating_mul(DISCARD_CEILING_FACTOR);
        if let Some(v) = var("CACHE_USERS_FILE") {
            c.users_file = Some(PathBuf::from(v));
        }
        if let Some(v) = var("CACHE_ANONYMOUS_ACCESS") {
            c.anonymous_access = match v.as_str() {
                "none" => Access::None,
                "read" => Access::Read,
                "readwrite" => Access::ReadWrite,
                _ => {
                    return Err(format!(
                        "CACHE_ANONYMOUS_ACCESS: expected none, read, or readwrite, got {v:?}"
                    ));
                }
            };
        }
        if let Some(v) = var("CACHE_ACCESS_LOG") {
            c.access_log = field("CACHE_ACCESS_LOG", parse_bool(&v))?;
        }
        c.validate()?;
        Ok(c)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.max_size.is_none() && self.max_age.is_none() && self.min_free_space.is_none() {
            return Err(
                "no eviction limit configured: set at least one of CACHE_MAX_SIZE, \
                 CACHE_MAX_AGE, CACHE_MIN_FREE_SPACE (an unbounded cache fills the disk)"
                    .into(),
            );
        }
        if self.max_connections > (u32::MAX >> 3) as usize {
            return Err("max_connections: too large".into());
        }
        Ok(())
    }
}

fn parse_addr(s: &str) -> Result<SocketAddr, String> {
    s.parse()
        .map_err(|_| format!("expected an address like 0.0.0.0:5071, got {s:?}"))
}

fn parse_optional<T>(
    s: &str,
    parse: impl Fn(&str) -> Result<T, String>,
) -> Result<Option<T>, String> {
    if s.eq_ignore_ascii_case("none") || s.eq_ignore_ascii_case("off") {
        Ok(None)
    } else {
        parse(s).map(Some)
    }
}

fn split_number(s: &str) -> Result<(u64, &str), String> {
    let s = s.trim();
    let digits = s.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return Err(format!("expected a number, got {s:?}"));
    }
    let n = s[..digits]
        .parse::<u64>()
        .map_err(|_| format!("number out of range in {s:?}"))?;
    Ok((n, s[digits..].trim()))
}

/// Parses sizes such as `200GiB`, `100MiB`, `512k`, `1GB`, or plain bytes.
/// `K`/`M`/`G`/`T` and the `iB` forms are powers of 1024; `KB`/`MB`/`GB`/`TB`
/// are powers of 1000.
pub fn parse_size(s: &str) -> Result<u64, String> {
    let (n, unit) = split_number(s)?;
    let mult: u64 = match unit.to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kib" => 1 << 10,
        "m" | "mib" => 1 << 20,
        "g" | "gib" => 1 << 30,
        "t" | "tib" => 1 << 40,
        "kb" => 1_000,
        "mb" => 1_000_000,
        "gb" => 1_000_000_000,
        "tb" => 1_000_000_000_000,
        _ => {
            return Err(format!(
                "unknown size unit in {s:?} (use B, KiB, MiB, GiB, TiB)"
            ));
        }
    };
    n.checked_mul(mult)
        .ok_or_else(|| format!("size out of range: {s:?}"))
}

/// Parses durations such as `500ms`, `60s`, `5m`, `2h`, `30d`. A unit is
/// required so that a bare number is never misread.
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let (n, unit) = split_number(s)?;
    let ms: u64 = match unit {
        "ms" => 1,
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => {
            return Err(format!(
                "expected a duration with a unit (ms, s, m, h, d), got {s:?}"
            ));
        }
    };
    // Capped so that adding a configured duration to a point in time can
    // never overflow.
    const MAX_MS: u64 = 100 * 365 * 86_400_000;
    n.checked_mul(ms)
        .filter(|ms| *ms <= MAX_MS)
        .map(Duration::from_millis)
        .ok_or_else(|| format!("duration out of range: {s:?}"))
}

fn parse_percent(s: &str) -> Result<f64, String> {
    let num = s.trim().strip_suffix('%').unwrap_or(s).trim();
    let ok_chars = !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    match num.parse::<f64>() {
        Ok(p) if ok_chars && (0.0..=100.0).contains(&p) => Ok(p),
        _ => Err(format!(
            "expected a percentage between 0% and 100%, got {s:?}"
        )),
    }
}

/// Parses `CACHE_MIN_FREE_SPACE`: a size, or a percentage of the volume.
pub fn parse_free_space(s: &str) -> Result<FreeSpace, String> {
    if s.trim().ends_with('%') {
        let p = parse_percent(s)?;
        if p >= 100.0 {
            return Err("must be below 100%".into());
        }
        Ok(FreeSpace::Percent(p))
    } else {
        parse_size(s).map(FreeSpace::Bytes)
    }
}

fn parse_bool(s: &str) -> Result<bool, String> {
    match s.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(format!("expected true or false, got {s:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn cfg(pairs: &[(&str, &str)]) -> Result<Config, String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Config::from_lookup(|k| map.get(k).cloned())
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("0"), Ok(0));
        assert_eq!(parse_size("1024"), Ok(1024));
        assert_eq!(parse_size("1KiB"), Ok(1024));
        assert_eq!(parse_size("100MiB"), Ok(100 << 20));
        assert_eq!(parse_size("200GiB"), Ok(200 << 30));
        assert_eq!(parse_size("200 gib"), Ok(200 << 30));
        assert_eq!(parse_size("2T"), Ok(2 << 40));
        assert_eq!(parse_size("1GB"), Ok(1_000_000_000));
        assert_eq!(parse_size("5kb"), Ok(5_000));
        assert!(parse_size("").is_err());
        assert!(parse_size("GiB").is_err());
        assert!(parse_size("-1").is_err());
        assert!(parse_size("1.5GiB").is_err());
        assert!(parse_size("10XB").is_err());
        assert!(parse_size("99999999999999999999").is_err());
        assert!(parse_size("99999999999TiB").is_err());
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("500ms"), Ok(Duration::from_millis(500)));
        assert_eq!(parse_duration("60s"), Ok(Duration::from_secs(60)));
        assert_eq!(parse_duration("1m"), Ok(Duration::from_secs(60)));
        assert_eq!(parse_duration("2h"), Ok(Duration::from_secs(7200)));
        assert_eq!(parse_duration("30d"), Ok(Duration::from_secs(30 * 86400)));
        assert!(parse_duration("60").is_err());
        assert!(parse_duration("s").is_err());
        assert!(parse_duration("1w").is_err());
        assert!(parse_duration("-5s").is_err());
        assert!(parse_duration("").is_err());
        assert!(parse_duration("36500d").is_ok());
        assert!(parse_duration("36501d").is_err());
        assert!(parse_duration("99999999999999999d").is_err());
    }

    #[test]
    fn free_space() {
        assert_eq!(parse_free_space("8GiB"), Ok(FreeSpace::Bytes(8 << 30)));
        assert_eq!(parse_free_space("10%"), Ok(FreeSpace::Percent(10.0)));
        assert_eq!(parse_free_space("2.5%"), Ok(FreeSpace::Percent(2.5)));
        assert!(parse_free_space("100%").is_err());
        assert!(parse_free_space("-1%").is_err());
        assert!(parse_free_space("abc%").is_err());
        assert_eq!(FreeSpace::Percent(10.0).resolve(1000), 100);
        assert_eq!(FreeSpace::Bytes(7).resolve(1000), 7);
    }

    #[test]
    fn defaults_and_overrides() {
        let c = cfg(&[]).unwrap();
        assert_eq!(c.listen.port(), 5071);
        assert_eq!(c.admin_listen.unwrap().port(), 9090);
        assert_eq!(c.min_free_space, Some(FreeSpace::Bytes(1 << 30)));
        assert_eq!(c.max_artifact_size, 100 << 20);
        assert_eq!(c.discard_ceiling, 400 << 20);
        assert_eq!(c.anonymous_access, Access::None);

        let c = cfg(&[
            ("CACHE_MAX_SIZE", "90GiB"),
            ("CACHE_MIN_FREE_SPACE", "8GiB"),
            ("CACHE_MAX_ARTIFACT_SIZE", "1000MiB"),
            ("CACHE_ADMIN_LISTEN", ""),
            ("CACHE_ANONYMOUS_ACCESS", "read"),
        ])
        .unwrap();
        assert_eq!(c.max_size, Some(90 << 30));
        assert_eq!(c.discard_ceiling, 4000 << 20);
        assert_eq!(c.admin_listen, None);
        assert_eq!(c.anonymous_access, Access::Read);
        assert_eq!(c.idle_timeout, IDLE_TIMEOUT);
    }

    #[test]
    fn invalid_values_are_rejected() {
        assert!(cfg(&[("CACHE_LISTEN", "nope")]).is_err());
        assert!(cfg(&[("CACHE_MAX_SIZE", "lots")]).is_err());
        assert!(cfg(&[("CACHE_MAX_SIZE", "0")]).is_err());
        assert!(cfg(&[("CACHE_ACCESS_LOG", "maybe")]).is_err());
        assert!(cfg(&[("CACHE_ANONYMOUS_ACCESS", "admin")]).is_err());
        let err = cfg(&[("CACHE_MAX_AGE", "soon")]).unwrap_err();
        assert!(err.starts_with("CACHE_MAX_AGE:"), "{err}");
    }

    #[test]
    fn refuses_to_start_without_any_limit() {
        assert!(cfg(&[("CACHE_MIN_FREE_SPACE", "none")]).is_err());
        assert!(cfg(&[("CACHE_MIN_FREE_SPACE", "0")]).is_err());
        assert!(cfg(&[("CACHE_MIN_FREE_SPACE", "none"), ("CACHE_MAX_AGE", "30d")]).is_ok());
        assert!(cfg(&[("CACHE_MIN_FREE_SPACE", "none"), ("CACHE_MAX_SIZE", "1GiB")]).is_ok());
    }
}
