use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Datelike, Local, NaiveDate, NaiveDateTime, TimeZone, Weekday};
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE, USER_AGENT};
use reqwest::Client;
use serde::{Deserialize, Serialize};

use crate::model::rrule::{parse_rrule, Freq};
use crate::model::{Event, SyncStatus};
use crate::sync::caldav::RemoteCalendarInfo;

#[derive(Debug, Deserialize)]
struct GraphCalendarListResponse {
    value: Option<Vec<GraphCalendarItem>>,
}

#[derive(Debug, Deserialize)]
struct GraphCalendarItem {
    id: String,
    name: String,
    #[serde(rename = "hexColor")]
    hex_color: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GraphEventsResponse {
    value: Option<Vec<GraphEventItem>>,
}

#[derive(Debug, Serialize, Deserialize)]
struct GraphDateTimeTimeZone {
    #[serde(rename = "dateTime")]
    date_time: String,
    #[serde(rename = "timeZone")]
    time_zone: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct GraphLocation {
    #[serde(rename = "displayName")]
    display_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GraphRecurrencePattern {
    #[serde(rename = "type")]
    pub pattern_type: String,
    #[serde(default = "default_interval")]
    pub interval: u32,
    #[serde(rename = "daysOfWeek", skip_serializing_if = "Option::is_none")]
    pub days_of_week: Option<Vec<String>>,
    #[serde(rename = "dayOfMonth", skip_serializing_if = "Option::is_none")]
    pub day_of_month: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub month: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index: Option<String>,
    #[serde(rename = "firstDayOfWeek", skip_serializing_if = "Option::is_none")]
    pub first_day_of_week: Option<String>,
}

fn default_interval() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GraphRecurrenceRange {
    #[serde(rename = "type")]
    pub range_type: String,
    #[serde(rename = "startDate", skip_serializing_if = "Option::is_none")]
    pub start_date: Option<String>,
    #[serde(rename = "endDate", skip_serializing_if = "Option::is_none")]
    pub end_date: Option<String>,
    #[serde(
        rename = "numberOfOccurrences",
        skip_serializing_if = "Option::is_none"
    )]
    pub number_of_occurrences: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GraphRecurrence {
    pub pattern: GraphRecurrencePattern,
    pub range: GraphRecurrenceRange,
}

#[derive(Debug, Serialize, Deserialize)]
struct GraphEventItem {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(rename = "changeKey", skip_serializing_if = "Option::is_none")]
    change_key: Option<String>,
    subject: Option<String>,
    #[serde(rename = "bodyPreview", skip_serializing_if = "Option::is_none")]
    body_preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    location: Option<GraphLocation>,
    #[serde(rename = "isAllDay")]
    is_all_day: Option<bool>,
    start: Option<GraphDateTimeTimeZone>,
    end: Option<GraphDateTimeTimeZone>,
    #[serde(skip_serializing_if = "Option::is_none")]
    recurrence: Option<GraphRecurrence>,
}

pub struct MicrosoftCalendarClient {
    client: Client,
    #[allow(dead_code)]
    access_token: String,
}

impl MicrosoftCalendarClient {
    pub fn new(access_token: String) -> Self {
        let mut headers = HeaderMap::new();
        let ua = format!("rcal/{}", crate::version());
        if let Ok(hv) = HeaderValue::from_str(&ua) {
            headers.insert(USER_AGENT, hv);
        }
        let auth_val = format!("Bearer {}", access_token);
        if let Ok(hv) = HeaderValue::from_str(&auth_val) {
            headers.insert(AUTHORIZATION, hv);
        }

        let client = Client::builder()
            .default_headers(headers)
            .build()
            .unwrap_or_default();

        Self {
            client,
            access_token,
        }
    }

    pub async fn list_calendars(&self) -> Result<Vec<RemoteCalendarInfo>> {
        let url = "https://graph.microsoft.com/v1.0/me/calendars";
        let res = self
            .client
            .get(url)
            .send()
            .await
            .with_context(|| "Failed to query Microsoft Graph calendars")?;

        if !res.status().is_success() {
            let status = res.status();
            let err = res.text().await.unwrap_or_default();
            return Err(anyhow!("Microsoft Graph API error ({}): {}", status, err));
        }

        let data: GraphCalendarListResponse = res.json().await?;
        let mut list = Vec::new();

        if let Some(items) = data.value {
            for item in items {
                list.push(RemoteCalendarInfo {
                    name: item.name,
                    href: item.id,
                    color_code: item.hex_color.or_else(|| Some("#0078D4".to_string())),
                    ctag: None,
                });
            }
        }

        Ok(list)
    }

    pub async fn list_events(
        &self,
        calendar_id: &str,
        local_calendar_id: &str,
    ) -> Result<Vec<Event>> {
        let url = format!(
            "https://graph.microsoft.com/v1.0/me/calendars/{}/events?$top=250",
            calendar_id
        );

        let res = self.client.get(&url).send().await.with_context(|| {
            format!(
                "Failed to query events from Microsoft calendar {}",
                calendar_id
            )
        })?;

        if !res.status().is_success() {
            let status = res.status();
            let err = res.text().await.unwrap_or_default();
            return Err(anyhow!("Microsoft Events API error ({}): {}", status, err));
        }

        let data: GraphEventsResponse = res.json().await?;
        let mut events = Vec::new();

        if let Some(items) = data.value {
            for item in items {
                if let (Some(start_time), Some(end_time)) = parse_graph_time(&item.start, &item.end)
                {
                    let all_day = item.is_all_day.unwrap_or(false);
                    let location = item.location.and_then(|l| l.display_name);
                    let rrule = item.recurrence.as_ref().and_then(graph_recurrence_to_rrule);

                    let ev = Event {
                        id: uuid::Uuid::new_v4().to_string(),
                        calendar_id: local_calendar_id.to_string(),
                        title: item.subject.unwrap_or_else(|| "(No title)".to_string()),
                        description: item.body_preview,
                        location,
                        start_time,
                        end_time,
                        all_day,
                        rrule,
                        sync_status: SyncStatus::Synced,
                        remote_id: item.id,
                        etag: item.change_key,
                        updated_at: Local::now(),
                    };
                    events.push(ev);
                }
            }
        }

        Ok(events)
    }

    pub async fn insert_event(
        &self,
        calendar_id: &str,
        event: &Event,
    ) -> Result<(String, Option<String>)> {
        let url = format!(
            "https://graph.microsoft.com/v1.0/me/calendars/{}/events",
            calendar_id
        );

        let payload = event_to_graph_payload(event);
        let res = self
            .client
            .post(&url)
            .header(CONTENT_TYPE, "application/json")
            .json(&payload)
            .send()
            .await?;

        if !res.status().is_success() {
            let status = res.status();
            let err = res.text().await.unwrap_or_default();
            return Err(anyhow!(
                "Microsoft Insert Event error ({}): {}",
                status,
                err
            ));
        }

        let created: GraphEventItem = res.json().await?;
        let remote_id = created
            .id
            .ok_or_else(|| anyhow!("Missing created event ID"))?;
        Ok((remote_id, created.change_key))
    }

    pub async fn update_event(
        &self,
        calendar_id: &str,
        remote_id: &str,
        event: &Event,
    ) -> Result<Option<String>> {
        let url = format!(
            "https://graph.microsoft.com/v1.0/me/calendars/{}/events/{}",
            calendar_id, remote_id
        );

        let payload = event_to_graph_payload(event);
        let res = self
            .client
            .patch(&url)
            .header(CONTENT_TYPE, "application/json")
            .json(&payload)
            .send()
            .await?;

        if !res.status().is_success() {
            let status = res.status();
            let err = res.text().await.unwrap_or_default();
            return Err(anyhow!(
                "Microsoft Update Event error ({}): {}",
                status,
                err
            ));
        }

        let updated: GraphEventItem = res.json().await?;
        Ok(updated.change_key)
    }

    pub async fn delete_event(&self, calendar_id: &str, remote_id: &str) -> Result<()> {
        let url = format!(
            "https://graph.microsoft.com/v1.0/me/calendars/{}/events/{}",
            calendar_id, remote_id
        );

        let res = self.client.delete(&url).send().await?;
        if !res.status().is_success() && res.status() != reqwest::StatusCode::NOT_FOUND {
            let status = res.status();
            let err = res.text().await.unwrap_or_default();
            return Err(anyhow!(
                "Microsoft Delete Event error ({}): {}",
                status,
                err
            ));
        }
        Ok(())
    }
}

fn parse_graph_time(
    start_opt: &Option<GraphDateTimeTimeZone>,
    end_opt: &Option<GraphDateTimeTimeZone>,
) -> (Option<DateTime<Local>>, Option<DateTime<Local>>) {
    if let (Some(s), Some(e)) = (start_opt, end_opt) {
        let s_dt = DateTime::parse_from_rfc3339(&s.date_time)
            .ok()
            .map(|dt| dt.with_timezone(&Local))
            .or_else(|| {
                NaiveDateTime::parse_from_str(&s.date_time, "%Y-%m-%dT%H:%M:%S%.f")
                    .ok()
                    .and_then(|ndt| Local.from_local_datetime(&ndt).single())
            });

        let e_dt = DateTime::parse_from_rfc3339(&e.date_time)
            .ok()
            .map(|dt| dt.with_timezone(&Local))
            .or_else(|| {
                NaiveDateTime::parse_from_str(&e.date_time, "%Y-%m-%dT%H:%M:%S%.f")
                    .ok()
                    .and_then(|ndt| Local.from_local_datetime(&ndt).single())
            });

        return (s_dt, e_dt);
    }
    (None, None)
}

fn event_to_graph_payload(event: &Event) -> GraphEventItem {
    let recurrence = event
        .rrule
        .as_deref()
        .and_then(|r| rrule_to_graph_recurrence(r, event.start_time.date_naive()));

    GraphEventItem {
        id: event.remote_id.clone(),
        change_key: None,
        subject: Some(event.title.clone()),
        body_preview: event.description.clone(),
        location: event.location.as_ref().map(|l| GraphLocation {
            display_name: Some(l.clone()),
        }),
        is_all_day: Some(event.all_day),
        start: Some(GraphDateTimeTimeZone {
            date_time: event.start_time.format("%Y-%m-%dT%H:%M:%S").to_string(),
            time_zone: "UTC".to_string(),
        }),
        end: Some(GraphDateTimeTimeZone {
            date_time: event.end_time.format("%Y-%m-%dT%H:%M:%S").to_string(),
            time_zone: "UTC".to_string(),
        }),
        recurrence,
    }
}

fn graph_day_to_rrule_code(day: &str) -> Option<&'static str> {
    match day.trim().to_ascii_lowercase().as_str() {
        "monday" => Some("MO"),
        "tuesday" => Some("TU"),
        "wednesday" => Some("WE"),
        "thursday" => Some("TH"),
        "friday" => Some("FR"),
        "saturday" => Some("SA"),
        "sunday" => Some("SU"),
        _ => None,
    }
}

fn weekday_to_graph_day(wd: Weekday) -> &'static str {
    match wd {
        Weekday::Mon => "monday",
        Weekday::Tue => "tuesday",
        Weekday::Wed => "wednesday",
        Weekday::Thu => "thursday",
        Weekday::Fri => "friday",
        Weekday::Sat => "saturday",
        Weekday::Sun => "sunday",
    }
}

fn graph_index_to_ord(index: Option<&str>) -> Option<i8> {
    match index?.trim().to_ascii_lowercase().as_str() {
        "first" => Some(1),
        "second" => Some(2),
        "third" => Some(3),
        "fourth" => Some(4),
        "last" => Some(-1),
        _ => None,
    }
}

fn ord_to_graph_index(ord: i8) -> &'static str {
    match ord {
        1 => "first",
        2 => "second",
        3 => "third",
        4 => "fourth",
        -1 => "last",
        _ => "first",
    }
}

/// Converts Microsoft Graph `PatternedRecurrence` into an RFC 5545 RRULE string.
pub fn graph_recurrence_to_rrule(rec: &GraphRecurrence) -> Option<String> {
    let p = &rec.pattern;
    let ptype = p.pattern_type.to_ascii_lowercase();
    let mut parts: Vec<String> = Vec::new();

    match ptype.as_str() {
        "daily" => {
            parts.push("FREQ=DAILY".to_string());
        }
        "weekly" => {
            parts.push("FREQ=WEEKLY".to_string());
            if let Some(ref days) = p.days_of_week {
                let codes: Vec<&str> = days
                    .iter()
                    .filter_map(|d| graph_day_to_rrule_code(d))
                    .collect();
                if !codes.is_empty() {
                    parts.push(format!("BYDAY={}", codes.join(",")));
                }
            }
            if let Some(ref first_day) = p.first_day_of_week {
                if let Some(code) = graph_day_to_rrule_code(first_day) {
                    if code != "MO" {
                        parts.push(format!("WKST={}", code));
                    }
                }
            }
        }
        "absolutemonthly" => {
            parts.push("FREQ=MONTHLY".to_string());
            if let Some(dom) = p.day_of_month {
                if dom != 0 {
                    parts.push(format!("BYMONTHDAY={}", dom));
                }
            }
        }
        "relativemonthly" => {
            parts.push("FREQ=MONTHLY".to_string());
            if let Some(ref days) = p.days_of_week {
                let ord_prefix = graph_index_to_ord(p.index.as_deref())
                    .map(|o| o.to_string())
                    .unwrap_or_default();
                let codes: Vec<String> = days
                    .iter()
                    .filter_map(|d| graph_day_to_rrule_code(d))
                    .map(|code| format!("{}{}", ord_prefix, code))
                    .collect();
                if !codes.is_empty() {
                    parts.push(format!("BYDAY={}", codes.join(",")));
                }
            }
        }
        "absoluteyearly" => {
            parts.push("FREQ=YEARLY".to_string());
            if let Some(m) = p.month {
                parts.push(format!("BYMONTH={}", m));
            }
            if let Some(dom) = p.day_of_month {
                if dom != 0 {
                    parts.push(format!("BYMONTHDAY={}", dom));
                }
            }
        }
        "relativeyearly" => {
            parts.push("FREQ=YEARLY".to_string());
            if let Some(m) = p.month {
                parts.push(format!("BYMONTH={}", m));
            }
            if let Some(ref days) = p.days_of_week {
                let ord_prefix = graph_index_to_ord(p.index.as_deref())
                    .map(|o| o.to_string())
                    .unwrap_or_default();
                let codes: Vec<String> = days
                    .iter()
                    .filter_map(|d| graph_day_to_rrule_code(d))
                    .map(|code| format!("{}{}", ord_prefix, code))
                    .collect();
                if !codes.is_empty() {
                    parts.push(format!("BYDAY={}", codes.join(",")));
                }
            }
        }
        _ => return None,
    }

    if p.interval > 1 {
        parts.push(format!("INTERVAL={}", p.interval));
    }

    match rec.range.range_type.to_ascii_lowercase().as_str() {
        "enddate" => {
            if let Some(ref end_d) = rec.range.end_date {
                let compact: String = end_d.chars().filter(|c| c.is_ascii_digit()).collect();
                if compact.len() >= 8 {
                    parts.push(format!("UNTIL={}", &compact[..8]));
                }
            }
        }
        "numbered" => {
            if let Some(n) = rec.range.number_of_occurrences {
                if n > 0 {
                    parts.push(format!("COUNT={}", n));
                }
            }
        }
        _ => {}
    }

    Some(parts.join(";"))
}

/// Converts an RFC 5545 RRULE string into Microsoft Graph `PatternedRecurrence`.
pub fn rrule_to_graph_recurrence(
    rrule_str: &str,
    start_date: NaiveDate,
) -> Option<GraphRecurrence> {
    let parsed = parse_rrule(rrule_str)?;
    let interval = parsed.interval.max(1);

    let pattern = match parsed.freq {
        Freq::Daily => GraphRecurrencePattern {
            pattern_type: "daily".to_string(),
            interval,
            days_of_week: None,
            day_of_month: None,
            month: None,
            index: None,
            first_day_of_week: None,
        },
        Freq::Weekly => {
            let days: Vec<String> = if parsed.by_day.is_empty() {
                vec![weekday_to_graph_day(start_date.weekday()).to_string()]
            } else {
                parsed
                    .by_day
                    .iter()
                    .map(|d| weekday_to_graph_day(d.weekday).to_string())
                    .collect()
            };
            GraphRecurrencePattern {
                pattern_type: "weekly".to_string(),
                interval,
                days_of_week: Some(days),
                day_of_month: None,
                month: None,
                index: None,
                first_day_of_week: Some(weekday_to_graph_day(parsed.wkst).to_string()),
            }
        }
        Freq::Monthly => {
            if let Some(first_by_day) = parsed.by_day.first() {
                let days: Vec<String> = parsed
                    .by_day
                    .iter()
                    .map(|d| weekday_to_graph_day(d.weekday).to_string())
                    .collect();
                GraphRecurrencePattern {
                    pattern_type: "relativeMonthly".to_string(),
                    interval,
                    days_of_week: Some(days),
                    day_of_month: None,
                    month: None,
                    index: Some(ord_to_graph_index(first_by_day.ord.unwrap_or(1)).to_string()),
                    first_day_of_week: None,
                }
            } else {
                let dom = parsed
                    .by_month_day
                    .first()
                    .copied()
                    .unwrap_or_else(|| start_date.day() as i32);
                GraphRecurrencePattern {
                    pattern_type: "absoluteMonthly".to_string(),
                    interval,
                    days_of_week: None,
                    day_of_month: Some(dom),
                    month: None,
                    index: None,
                    first_day_of_week: None,
                }
            }
        }
        Freq::Yearly => {
            let month = parsed
                .by_month
                .first()
                .copied()
                .unwrap_or_else(|| start_date.month());
            if let Some(first_by_day) = parsed.by_day.first() {
                let days: Vec<String> = parsed
                    .by_day
                    .iter()
                    .map(|d| weekday_to_graph_day(d.weekday).to_string())
                    .collect();
                GraphRecurrencePattern {
                    pattern_type: "relativeYearly".to_string(),
                    interval,
                    days_of_week: Some(days),
                    day_of_month: None,
                    month: Some(month),
                    index: Some(ord_to_graph_index(first_by_day.ord.unwrap_or(1)).to_string()),
                    first_day_of_week: None,
                }
            } else {
                let dom = parsed
                    .by_month_day
                    .first()
                    .copied()
                    .unwrap_or_else(|| start_date.day() as i32);
                GraphRecurrencePattern {
                    pattern_type: "absoluteYearly".to_string(),
                    interval,
                    days_of_week: None,
                    day_of_month: Some(dom),
                    month: Some(month),
                    index: None,
                    first_day_of_week: None,
                }
            }
        }
    };

    let start_str = start_date.format("%Y-%m-%d").to_string();
    let range = if let Some(until) = parsed.until {
        GraphRecurrenceRange {
            range_type: "endDate".to_string(),
            start_date: Some(start_str),
            end_date: Some(until.format("%Y-%m-%d").to_string()),
            number_of_occurrences: None,
        }
    } else if let Some(count) = parsed.count {
        GraphRecurrenceRange {
            range_type: "numbered".to_string(),
            start_date: Some(start_str),
            end_date: None,
            number_of_occurrences: Some(count),
        }
    } else {
        GraphRecurrenceRange {
            range_type: "noEnd".to_string(),
            start_date: Some(start_str),
            end_date: None,
            number_of_occurrences: None,
        }
    };

    Some(GraphRecurrence { pattern, range })
}
