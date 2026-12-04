//! Opt-in startup settings. Every value is read once at the launcher boundary;
//! an unset or empty enable flag keeps the feature, and its cost, absent.

/// Enables the experimental difficulty assessment (`1`/`true`; unset, empty,
/// `0` or `false` disable it).
pub const ENABLE: &str = "EEZ_COMPOSER_XCHAIN_DIFFICULTY";
/// Number of recent canonical L1 blocks in the warm-slot window (default 10).
pub const WINDOW_BLOCKS: &str = "EEZ_COMPOSER_XCHAIN_DIFFICULTY_WINDOW_BLOCKS";
/// Window transactions that must change a slot before it is warm (default 3).
pub const WARM_MIN: &str = "EEZ_COMPOSER_XCHAIN_DIFFICULTY_WARM_MIN";
/// Payment multiplier for difficult transactions, in percent (default 110).
pub const FEE_PERCENT: &str = "EEZ_COMPOSER_XCHAIN_DIFFICULTY_FEE_PERCENT";

pub const DEFAULT_WINDOW_BLOCKS: u64 = 10;
pub const DEFAULT_WARM_MIN: u32 = 3;
pub const DEFAULT_FEE_PERCENT: u16 = 110;
const MAX_WINDOW_BLOCKS: u64 = 256;
const MAX_FEE_PERCENT: u16 = 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    pub window_blocks: u64,
    pub warm_min: u32,
    pub fee_percent: u16,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            window_blocks: DEFAULT_WINDOW_BLOCKS,
            warm_min: DEFAULT_WARM_MIN,
            fee_percent: DEFAULT_FEE_PERCENT,
        }
    }
}

impl Config {
    /// `Ok(None)` when disabled. Tuning values without the enable flag are a
    /// configuration conflict, not a silent no-op.
    pub fn parse(
        mut get: impl FnMut(&str) -> Result<Option<String>, String>,
    ) -> Result<Option<Self>, String> {
        let mut read = |name: &str| -> Result<Option<String>, String> {
            Ok(get(name)?
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty()))
        };
        let enabled = match read(ENABLE)?.as_deref() {
            None | Some("0" | "false") => false,
            Some("1" | "true") => true,
            Some(_) => return Err(format!("{ENABLE} must be 1, true, 0 or false")),
        };
        let window = read(WINDOW_BLOCKS)?;
        let warm_min = read(WARM_MIN)?;
        let fee_percent = read(FEE_PERCENT)?;
        if !enabled {
            if let Some(name) = [
                (WINDOW_BLOCKS, &window),
                (WARM_MIN, &warm_min),
                (FEE_PERCENT, &fee_percent),
            ]
            .into_iter()
            .find_map(|(name, value)| value.is_some().then_some(name))
            {
                return Err(format!("{name} requires {ENABLE}=1"));
            }
            return Ok(None);
        }
        let integer = |name: &str, value: Option<String>, default: u64, max: u64, min: u64| {
            let Some(value) = value else {
                return Ok(default);
            };
            value
                .parse::<u64>()
                .ok()
                .filter(|value| (min..=max).contains(value))
                .ok_or_else(|| format!("{name} must be an integer between {min} and {max}"))
        };
        Ok(Some(Self {
            window_blocks: integer(
                WINDOW_BLOCKS,
                window,
                DEFAULT_WINDOW_BLOCKS,
                MAX_WINDOW_BLOCKS,
                1,
            )?,
            warm_min: u32::try_from(integer(
                WARM_MIN,
                warm_min,
                u64::from(DEFAULT_WARM_MIN),
                u64::from(u32::MAX),
                1,
            )?)
            .expect("bounded by u32::MAX"),
            fee_percent: u16::try_from(integer(
                FEE_PERCENT,
                fee_percent,
                u64::from(DEFAULT_FEE_PERCENT),
                u64::from(MAX_FEE_PERCENT),
                100,
            )?)
            .expect("bounded by MAX_FEE_PERCENT"),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn parse(values: &[(&str, &str)]) -> Result<Option<Config>, String> {
        let values: HashMap<_, _> = values.iter().copied().collect();
        Config::parse(|name| Ok(values.get(name).map(|value| (*value).to_owned())))
    }

    #[test]
    fn absent_empty_and_false_disable_without_defaults() {
        assert_eq!(parse(&[]).unwrap(), None);
        assert_eq!(parse(&[(ENABLE, "")]).unwrap(), None);
        assert_eq!(parse(&[(ENABLE, "0")]).unwrap(), None);
        assert_eq!(parse(&[(ENABLE, "false")]).unwrap(), None);
        // Compose renders unset passthrough variables as empty strings.
        assert_eq!(
            parse(&[(ENABLE, ""), (WINDOW_BLOCKS, ""), (FEE_PERCENT, " ")]).unwrap(),
            None
        );
    }

    #[test]
    fn enabled_uses_documented_defaults_and_bounds() {
        assert_eq!(parse(&[(ENABLE, "1")]).unwrap(), Some(Config::default()));
        assert_eq!(
            parse(&[
                (ENABLE, "true"),
                (WINDOW_BLOCKS, "20"),
                (WARM_MIN, "5"),
                (FEE_PERCENT, "150")
            ])
            .unwrap(),
            Some(Config {
                window_blocks: 20,
                warm_min: 5,
                fee_percent: 150
            })
        );
        for (name, value) in [
            (WINDOW_BLOCKS, "0"),
            (WINDOW_BLOCKS, "257"),
            (WARM_MIN, "0"),
            (WARM_MIN, "-1"),
            (FEE_PERCENT, "99"),
            (FEE_PERCENT, "1001"),
            (FEE_PERCENT, "1.1"),
        ] {
            assert!(
                parse(&[(ENABLE, "1"), (name, value)]).is_err(),
                "{name}={value}"
            );
        }
        assert!(parse(&[(ENABLE, "yes")]).is_err());
    }

    #[test]
    fn tuning_without_enable_is_a_conflict() {
        for name in [WINDOW_BLOCKS, WARM_MIN, FEE_PERCENT] {
            assert!(parse(&[(name, "10")]).unwrap_err().contains(ENABLE));
            assert!(parse(&[(ENABLE, "0"), (name, "10")]).is_err());
        }
    }
}
