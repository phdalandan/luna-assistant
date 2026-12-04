//! Answers `get_details`: automations, device details, and recent activity. Read on demand from
//! Home Assistant through fixed read-only queries, never through free-form requests.
use std::fmt::Write;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

use super::tools::Topic;
use super::{Home, context};
use crate::actions::{self, Target};
use crate::home_assistant::model::{Entity, Home as HomeModel};
use crate::home_assistant::{HaError, HomeApi, Query};

/// Related searches and device descriptions cover at most this many entities per call.
const MAX_SUBJECTS: usize = 5;
const MAX_AUTOMATIONS: usize = 10;
/// Long automations are cut so one answer cannot fill the context window.
const MAX_CONFIG_CHARS: usize = 1500;
const MAX_DEVICE_ENTITIES: usize = 20;
const MAX_ACTIVITY_ENTITIES: usize = 10;
const MAX_ACTIVITY: usize = 15;
const ACTIVITY_WINDOW_SECONDS: i64 = 24 * 60 * 60;
const RELATED_KINDS: [&str; 3] = ["automation", "script", "scene"];

pub async fn describe<A: HomeApi>(home: &Home<'_, A>, topic: Topic, target: &Target) -> String {
    let ids: Vec<String> = match actions::select(&home.cache.read(), target) {
        Ok(selection) => selection
            .entities
            .iter()
            .map(|selected| selected.entity.id.clone())
            .collect(),
        Err(error) => {
            log::info!("tool call rejected: {error}");
            return format!("Rejected: {error}");
        }
    };
    if ids.is_empty() {
        return "No matching entities.".into();
    }
    let result = match topic {
        Topic::Automations => automations(home, &ids).await,
        Topic::Device => Ok(devices(&home.cache.read(), &ids)),
        Topic::Activity => activity(home, &ids).await,
    };
    result.unwrap_or_else(|error| {
        log::warn!("reading {topic:?} details failed: {error}");
        match error {
            HaError::Request { code, .. } if code == "unauthorized" => {
                "Home Assistant did not allow reading this. Tell the user it needs an administrator access token.".into()
            }
            _ => "Home Assistant could not answer this right now. Tell the user to try again.".into(),
        }
    })
}

/// "Last ran 2 h 5 min ago" for automations and scripts that have run.
pub fn last_ran(entity: &Entity) -> Option<String> {
    let triggered = entity.attributes.get("last_triggered")?.as_str()?;
    Some(format!("last ran {}", ago(parse_utc(triggered)?)))
}

async fn automations<A: HomeApi>(home: &Home<'_, A>, ids: &[String]) -> Result<String, HaError> {
    let (mut found, devices): (Vec<String>, Vec<String>) = ids
        .iter()
        .cloned()
        .partition(|id| RELATED_KINDS.contains(&domain(id)));
    if devices.len() > MAX_SUBJECTS {
        return Ok(format!(
            "{} entities match. Name at most {MAX_SUBJECTS} devices.",
            devices.len()
        ));
    }
    for id in &devices {
        let related = home
            .api
            .query(&Query::Related {
                entity_id: id.clone(),
            })
            .await?;
        for kind in RELATED_KINDS {
            let ids = related[kind].as_array().into_iter().flatten();
            for related_id in ids.filter_map(Value::as_str) {
                if !found.iter().any(|known| known == related_id) {
                    found.push(related_id.to_owned());
                }
            }
        }
    }
    if found.is_empty() {
        return Ok("No automations, scripts, or scenes use this.".into());
    }
    let hidden = found.len().saturating_sub(MAX_AUTOMATIONS);
    found.truncate(MAX_AUTOMATIONS);

    let mut text = String::new();
    for id in &found {
        let summary = {
            let snapshot = home.cache.read();
            snapshot.entity(id).map(|entity| summary(&snapshot, entity))
        };
        let Some(summary) = summary else {
            continue;
        };
        text.push_str(&summary);
        let query = match domain(id) {
            "automation" => Query::AutomationConfig {
                entity_id: id.clone(),
            },
            "script" => Query::ScriptConfig {
                entity_id: id.clone(),
            },
            _ => continue,
        };
        match home.api.query(&query).await {
            Ok(config) => {
                let _ = writeln!(text, "  Configuration: {}", configuration(&config));
            }
            Err(error) => {
                log::warn!("reading the configuration of {id} failed: {error}");
                text.push_str("  Configuration unavailable.\n");
            }
        }
    }
    if hidden > 0 {
        let _ = writeln!(text, "{hidden} more not shown.");
    }
    Ok(text)
}

/// "- Front Porch on at sunset [automation.front_porch]: on, last ran 3 h ago". Scenes list
/// the devices they set.
fn summary(home: &HomeModel, entity: &Entity) -> String {
    let mut details = vec![entity.state.clone()];
    details.extend(last_ran(entity));
    if entity.domain() == "scene" {
        let members: Vec<&str> = entity
            .attributes
            .get("entity_id")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|id| home.entity(id).map_or(id, |member| member.name.as_str()))
            .collect();
        if !members.is_empty() {
            details.push(format!("sets {}", members.join(", ")));
        }
    }
    format!(
        "- {} [{}]: {}\n",
        entity.name,
        entity.id,
        details.join(", ")
    )
}

/// The configuration without its ID and name, which the summary already gives.
fn configuration(response: &Value) -> String {
    let mut config = response.get("config").cloned().unwrap_or(Value::Null);
    if let Some(object) = config.as_object_mut() {
        object.remove("id");
        object.remove("alias");
    }
    let text = config.to_string();
    match text.char_indices().nth(MAX_CONFIG_CHARS) {
        Some((end, _)) => format!("{} (cut short)", &text[..end]),
        None => text,
    }
}

fn devices(home: &HomeModel, ids: &[String]) -> String {
    let mut device_ids: Vec<&str> = Vec::new();
    let mut text = String::new();
    for id in ids {
        match home.device_of(id) {
            Some(device) if !device_ids.contains(&device.id.as_str()) => {
                device_ids.push(&device.id)
            }
            Some(_) => {}
            None => {
                let name = home.entity(id).map_or(id.as_str(), |entity| &entity.name);
                let integration = home
                    .integration_of(id)
                    .map(|platform| format!(", from the {platform} integration"))
                    .unwrap_or_default();
                let _ = writeln!(text, "- {name} [{id}]: not part of a device{integration}");
            }
        }
    }
    if device_ids.len() > MAX_SUBJECTS {
        return format!(
            "{} devices match. Name at most {MAX_SUBJECTS} devices.",
            device_ids.len()
        );
    }
    for device_id in device_ids {
        let Some(device) = home.device(device_id) else {
            continue;
        };
        let entities = home.entities_of_device(device_id);
        let mut facts = Vec::new();
        let made = [device.manufacturer.as_deref(), device.model.as_deref()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ");
        if !made.is_empty() {
            facts.push(made);
        }
        if let Some(version) = &device.sw_version {
            facts.push(format!("firmware {version}"));
        }
        if let Some(version) = &device.hw_version {
            facts.push(format!("hardware {version}"));
        }
        if let Some(platform) = entities
            .first()
            .and_then(|entity| home.integration_of(&entity.id))
        {
            facts.push(format!("{platform} integration"));
        }
        if let Some(area) = device.area_id.as_deref().and_then(|id| home.area(id)) {
            facts.push(format!("in {}", area.name));
        }
        for (kind, value) in &device.connections {
            facts.push(format!("{} {value}", kind.to_uppercase()));
        }
        if let Some(parent) = device
            .via_device_id
            .as_deref()
            .and_then(|id| home.device(id))
            .and_then(|parent| parent.display_name())
        {
            facts.push(format!("connected through {parent}"));
        }
        let name = device.display_name().unwrap_or(device_id);
        let _ = writeln!(text, "- Device {name}: {}", facts.join(", "));
        text.push_str("  Entities:\n");
        for entity in entities.iter().take(MAX_DEVICE_ENTITIES) {
            let _ = write!(text, "  {}", context::describe(home, entity));
        }
        if entities.len() > MAX_DEVICE_ENTITIES {
            let _ = writeln!(
                text,
                "  {} more not shown.",
                entities.len() - MAX_DEVICE_ENTITIES
            );
        }
    }
    text
}

async fn activity<A: HomeApi>(home: &Home<'_, A>, ids: &[String]) -> Result<String, HaError> {
    if ids.len() > MAX_ACTIVITY_ENTITIES {
        return Ok(format!(
            "{} entities match. Name at most {MAX_ACTIVITY_ENTITIES} devices.",
            ids.len()
        ));
    }
    let now = now_seconds();
    let response = home
        .api
        .query(&Query::Logbook {
            entity_ids: ids.to_vec(),
            start_time: iso_utc(now - ACTIVITY_WINDOW_SECONDS),
        })
        .await?;
    let entries = response.as_array().map(Vec::as_slice).unwrap_or_default();
    if entries.is_empty() {
        return Ok("No changes in the last 24 hours.".into());
    }
    let snapshot = home.cache.read();
    let mut text = String::from("Most recent last:\n");
    for entry in &entries[entries.len().saturating_sub(MAX_ACTIVITY)..] {
        let id = entry["entity_id"].as_str().unwrap_or_default();
        let name = entry["name"]
            .as_str()
            .or_else(|| snapshot.entity(id).map(|entity| entity.name.as_str()))
            .unwrap_or(id);
        let what = entry["state"]
            .as_str()
            .or_else(|| entry["message"].as_str())
            .unwrap_or("changed");
        let when = entry["when"]
            .as_f64()
            .map(|seconds| format!(", {}", ago(seconds as i64)))
            .unwrap_or_default();
        let _ = writeln!(text, "- {name}: {what}{when}{}", cause(entry));
    }
    Ok(text)
}

/// What made a logbook change happen: an automation, a script, a person, or a service call.
fn cause(entry: &Value) -> String {
    let text = |key: &str| entry[key].as_str().filter(|value| !value.is_empty());
    if let Some(name) = text("context_entity_id_name").or_else(|| text("context_name")) {
        let kind = text("context_entity_id")
            .map(domain)
            .or_else(|| text("context_domain"))
            .unwrap_or("something");
        return format!(" (by {kind} {name})");
    }
    if text("context_user_id").is_some() {
        return " (by a person)".into();
    }
    match (text("context_domain"), text("context_service")) {
        (Some(domain), Some(service)) => format!(" (by a {domain}.{service} call)"),
        _ => String::new(),
    }
}

fn domain(id: &str) -> &str {
    id.split_once('.').map_or("", |(domain, _)| domain)
}

/// A duration from the computer's clock, so it never depends on time zones.
fn ago(seconds: i64) -> String {
    let elapsed = (now_seconds() - seconds).max(0);
    let minutes = elapsed / 60;
    match (minutes / 60, minutes % 60) {
        (0, 0) => "just now".into(),
        (0, minutes) => format!("{minutes} min ago"),
        (hours, _) if hours >= 48 => format!("{} days ago", hours / 24),
        (hours, 0) => format!("{hours} h ago"),
        (hours, minutes) => format!("{hours} h {minutes} min ago"),
    }
}

fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

/// Seconds since 1970 to "2026-12-04T13:07:00+00:00".
fn iso_utc(seconds: i64) -> String {
    let (days, rest) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}+00:00",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// Home Assistant's UTC timestamps, such as "2026-12-03T17:20:01.123456+00:00".
fn parse_utc(text: &str) -> Option<i64> {
    let (date, time) = text.split_once('T')?;
    let mut date = date.split('-').map(str::parse::<i64>);
    let (year, month, day) = (date.next()?.ok()?, date.next()?.ok()?, date.next()?.ok()?);
    let utc = time
        .strip_suffix("+00:00")
        .or_else(|| time.strip_suffix('Z'))?;
    let mut clock = utc.split(':');
    let hours: i64 = clock.next()?.parse().ok()?;
    let minutes: i64 = clock.next()?.parse().ok()?;
    let seconds: f64 = clock.next()?.parse().ok()?;
    Some(days_from_civil(year, month, day) * 86_400 + hours * 3600 + minutes * 60 + seconds as i64)
}

/// Howard Hinnant's date algorithms for the proleptic Gregorian calendar.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_round_trip_through_the_calendar() {
        let seconds = parse_utc("2026-12-03T17:20:01.123456+00:00").unwrap();
        assert_eq!(iso_utc(seconds), "2026-12-03T17:20:01+00:00");
        assert_eq!(parse_utc("2024-02-29T00:00:00Z"), Some(1_709_164_800));
        assert_eq!(iso_utc(0), "1970-01-01T00:00:00+00:00");
        assert_eq!(parse_utc("2026-12-03T17:20:01-05:00"), None);
    }

    #[test]
    fn durations_read_naturally() {
        let now = now_seconds();
        assert_eq!(ago(now), "just now");
        assert_eq!(ago(now - 5 * 60), "5 min ago");
        assert_eq!(ago(now - 3 * 3600), "3 h ago");
        assert_eq!(ago(now - 3 * 3600 - 120), "3 h 2 min ago");
        assert_eq!(ago(now - 3 * 86_400), "3 days ago");
    }

    #[test]
    fn logbook_causes_name_the_automation_or_person() {
        let automation = serde_json::json!({
            "context_entity_id": "automation.porch_on_at_sunset",
            "context_entity_id_name": "Porch on at sunset",
        });
        assert_eq!(cause(&automation), " (by automation Porch on at sunset)");
        let person = serde_json::json!({"context_user_id": "abc"});
        assert_eq!(cause(&person), " (by a person)");
        assert_eq!(cause(&serde_json::json!({})), "");
    }
}
