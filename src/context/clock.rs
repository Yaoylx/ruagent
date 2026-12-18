//! Runtime time is projected, never added to the user's original text.
use chrono::{DateTime, Datelike, FixedOffset, Local, Utc, Weekday};

pub(crate) fn weekday(day: Weekday) -> &'static str {
    match day {
        Weekday::Mon => "Mon",
        Weekday::Tue => "Tue",
        Weekday::Wed => "Wed",
        Weekday::Thu => "Thu",
        Weekday::Fri => "Fri",
        Weekday::Sat => "Sat",
        Weekday::Sun => "Sun",
    }
}
pub(crate) trait Clock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
    fn local(&self, instant: DateTime<Utc>) -> DateTime<FixedOffset>;
}
pub(crate) struct RequestClock {
    instant: DateTime<Utc>,
    source: std::sync::Arc<dyn Clock>,
}
impl RequestClock {
    pub(crate) fn capture(source: std::sync::Arc<dyn Clock>) -> Self {
        Self {
            instant: source.now(),
            source,
        }
    }
}
impl Clock for RequestClock {
    fn now(&self) -> DateTime<Utc> {
        self.instant
    }
    fn local(&self, instant: DateTime<Utc>) -> DateTime<FixedOffset> {
        self.source.local(instant)
    }
}
pub(crate) fn timestamp_warnings(records: &[crate::context::ContextMessage]) -> Vec<String> {
    records
        .iter()
        .filter(|m| m.origin == crate::context::Origin::UserInput)
        .filter_map(|message| {
            let timestamp = message.metadata.get("timestamp")?;
            if timestamp
                .as_str()
                .is_some_and(|s| DateTime::parse_from_rfc3339(s).is_ok())
            {
                return None;
            }
            Some(format!(
                "{}: invalid metadata.timestamp; no time marker was generated",
                message
                    .metadata
                    .get("message_ref")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("message {}", message.id.value()))
            ))
        })
        .collect()
}

pub(crate) struct SystemClock;
impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
    fn local(&self, instant: DateTime<Utc>) -> DateTime<FixedOffset> {
        instant.with_timezone(&Local).fixed_offset()
    }
}
pub(crate) fn current_line(clock: &dyn Clock) -> String {
    let local = clock.local(clock.now());
    format!(
        "Current time: {} {} {} {}",
        local.format("%Y-%m-%d"),
        weekday(local.weekday()),
        local.format("%H:%M"),
        local.format("%:z")
    )
}
pub(crate) fn user_marker(
    message: &crate::context::ContextMessage,
    clock: &dyn Clock,
) -> Option<String> {
    if message.origin != crate::context::Origin::UserInput {
        return None;
    }
    let instant =
        DateTime::parse_from_rfc3339(message.metadata.get("timestamp")?.as_str()?).ok()?;
    let local = clock.local(instant.with_timezone(&Utc));
    Some(format!(
        "〔{} {} {}〕",
        local.format("%Y-%m-%d"),
        weekday(local.weekday()),
        local.format("%H:%M")
    ))
}
