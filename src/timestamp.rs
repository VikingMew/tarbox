//! Preserve the public UTC wire format and fixed microseconds in existing ledger entries.
use serde::{Deserialize, Serialize};
use time::{Duration, OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Ord, PartialOrd, sqlx::Type)]
#[sqlx(transparent)]
pub struct Timestamp(OffsetDateTime);

impl Timestamp {
    pub fn now() -> Self {
        Self(OffsetDateTime::now_utc())
    }
    pub fn date(self) -> time::Date {
        self.0.date()
    }
    pub fn timestamp(self) -> i64 {
        self.0.unix_timestamp()
    }
    pub fn timestamp_micros(self) -> i128 {
        self.0.unix_timestamp_nanos().div_euclid(1000)
    }
    pub fn micros_rfc3339(self) -> String {
        self.0
            .format(time::macros::format_description!(
                "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:6]Z"
            ))
            .expect("UTC format")
    }
    pub fn to_rfc3339(self) -> String {
        self.to_string()
    }
}
impl From<std::time::SystemTime> for Timestamp {
    fn from(t: std::time::SystemTime) -> Self {
        Self(t.into())
    }
}
impl From<Timestamp> for std::time::SystemTime {
    fn from(t: Timestamp) -> Self {
        t.0.into()
    }
}
impl std::fmt::Display for Timestamp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let n = self.0.nanosecond();
        let s = self.0.format(&Rfc3339).map_err(|_| std::fmt::Error)?;
        if n == 0 {
            return f.write_str(&s);
        }
        let digits = if n.is_multiple_of(1_000_000) {
            3
        } else if n.is_multiple_of(1000) {
            6
        } else {
            9
        };
        let (date, fraction) = s.split_once('.').ok_or(std::fmt::Error)?;
        write!(f, "{date}.{:0<digits$}Z", fraction.trim_end_matches('Z'))
    }
}
impl std::str::FromStr for Timestamp {
    type Err = time::error::Parse;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        OffsetDateTime::parse(s, &Rfc3339).map(|t| Self(t.to_offset(UtcOffset::UTC)))
    }
}
impl Serialize for Timestamp {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}
impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?.parse().map_err(serde::de::Error::custom)
    }
}
impl std::ops::Add<Duration> for Timestamp {
    type Output = Self;
    fn add(self, d: Duration) -> Self {
        Self(self.0 + d)
    }
}
impl std::ops::Sub<Duration> for Timestamp {
    type Output = Self;
    fn sub(self, d: Duration) -> Self {
        Self(self.0 - d)
    }
}
impl std::ops::Sub for Timestamp {
    type Output = Duration;
    fn sub(self, t: Self) -> Duration {
        self.0 - t.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wire_precision() {
        for (input, expected) in [
            ("2026-01-01T08:00:00+08:00", "2026-01-01T00:00:00Z"),
            ("2026-01-01T00:00:00.1Z", "2026-01-01T00:00:00.100Z"),
            ("2026-01-01T00:00:00.1234Z", "2026-01-01T00:00:00.123400Z"),
            ("2026-01-01T00:00:00.1234567Z", "2026-01-01T00:00:00.123456700Z"),
        ] {
            let t: Timestamp = input.parse().unwrap();
            assert_eq!(serde_json::json!(t), expected);
            assert_eq!(
                serde_json::from_value::<Timestamp>(serde_json::json!(expected)).unwrap(),
                t
            );
            assert_eq!(t.micros_rfc3339().len(), 27);
        }
    }
}
