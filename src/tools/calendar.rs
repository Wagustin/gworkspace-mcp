use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::auth::Ctx;
use crate::error::{Error, Result};
use crate::google::Api;
use crate::util;

fn default_primary() -> String {
    "primary".to_string()
}

fn default_list_events_max_results() -> i64 {
    25
}

fn default_true() -> bool {
    true
}

fn parse_args<T: for<'de> Deserialize<'de>>(args: Value) -> Result<T> {
    serde_json::from_value(args).map_err(|err| Error::User(format!("Invalid arguments: {err}")))
}

fn api_error_message(err: &Error) -> String {
    match err {
        Error::Api { message, .. } if !message.is_empty() => message.clone(),
        Error::Api { .. } => "Unknown error".to_string(),
        other => {
            let msg = other.to_string();
            if msg.is_empty() {
                "Unknown error".to_string()
            } else {
                msg
            }
        }
    }
}

fn to_pretty_json<T: Serialize>(value: &T) -> Result<String> {
    serde_json::to_string_pretty(value)
        .map_err(|err| Error::User(format!("Failed to serialize response: {err}")))
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
enum SendUpdates {
    All,
    ExternalOnly,
    #[default]
    None,
}

impl SendUpdates {
    fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::ExternalOnly => "externalOnly",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct EventDateTime {
    #[serde(skip_serializing_if = "Option::is_none")]
    date_time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    time_zone: Option<String>,
}

impl EventDateTime {
    fn validate(&self) -> Result<()> {
        let has_dt = self.date_time.as_deref().is_some_and(|s| !s.is_empty());
        let has_date = self.date.as_deref().is_some_and(|s| !s.is_empty());
        if !has_dt && !has_date {
            return Err(Error::User(
                "Provide either dateTime (timed event) or date (all-day event).".to_string(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct EventAttendee {
    email: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    optional: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ListEventsArgs {
    #[serde(default = "default_primary")]
    calendar_id: String,
    q: Option<String>,
    time_min: Option<String>,
    time_max: Option<String>,
    #[serde(default = "default_list_events_max_results")]
    max_results: i64,
    #[serde(default = "default_true")]
    single_events: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ListEventAttendeeOut {
    #[serde(skip_serializing_if = "Option::is_none")]
    email: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_status: Option<Value>,
    optional: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ListEventOut {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<Value>,
    summary: Value,
    description: Value,
    location: Value,
    start: Value,
    end: Value,
    attendees: Vec<ListEventAttendeeOut>,
    organizer: Value,
    html_link: Value,
    recurring_event_id: Value,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ListEventsOut {
    events: Vec<ListEventOut>,
    count: usize,
    next_page_token: Value,
}

pub async fn list_events(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: ListEventsArgs = parse_args(args)?;
    util::validate_resource_id("calendarId", &parsed.calendar_id)?;
    if !(1..=2500).contains(&parsed.max_results) {
        return Err(Error::User(
            "maxResults must be an integer between 1 and 2500.".to_string(),
        ));
    }

    let client = ctx.client().await?;
    let time_min = parsed.time_min.unwrap_or_else(util::iso_now_millis);
    eprintln!(
        "Listing calendar events on {} (timeMin={}, q={})",
        parsed.calendar_id,
        time_min,
        parsed.q.as_deref().unwrap_or("none")
    );

    let mut query = vec![
        ("timeMin", time_min),
        ("maxResults", parsed.max_results.to_string()),
        ("singleEvents", parsed.single_events.to_string()),
    ];
    if let Some(ref q) = parsed.q {
        query.push(("q", q.clone()));
    }
    if let Some(ref time_max) = parsed.time_max {
        query.push(("timeMax", time_max.clone()));
    }
    if parsed.single_events {
        query.push(("orderBy", "startTime".to_string()));
    }

    let path = format!("calendars/{}/events", util::seg(&parsed.calendar_id));
    let data = client
        .get_json(Api::Calendar, &path, &query)
        .await
        .map_err(|err| {
            let msg = api_error_message(&err);
            eprintln!("Error listing calendar events: {msg}");
            if matches!(err, Error::Auth(_) | Error::User(_)) {
                return err;
            }
            match err.code() {
                Some(404) => Error::User(format!("Calendar not found (ID: {}).", parsed.calendar_id)),
                Some(403) => Error::User(
                    "Permission denied. Confirm the calendar.events scope was granted during consent."
                        .to_string(),
                ),
                _ => Error::User(format!("Failed to list events: {msg}")),
            }
        })?;

    let items = data
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let events: Vec<ListEventOut> = items
        .iter()
        .map(|event| {
            let attendees = event
                .get("attendees")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|a| ListEventAttendeeOut {
                            email: a.get("email").cloned(),
                            response_status: a.get("responseStatus").cloned(),
                            optional: a.get("optional").and_then(Value::as_bool).unwrap_or(false),
                        })
                        .collect()
                })
                .unwrap_or_default();

            ListEventOut {
                id: event.get("id").cloned(),
                status: event.get("status").cloned(),
                summary: event.get("summary").cloned().unwrap_or(Value::Null),
                description: event.get("description").cloned().unwrap_or(Value::Null),
                location: event.get("location").cloned().unwrap_or(Value::Null),
                start: event.get("start").cloned().unwrap_or(Value::Null),
                end: event.get("end").cloned().unwrap_or(Value::Null),
                attendees,
                organizer: event
                    .get("organizer")
                    .and_then(|o| o.get("email"))
                    .cloned()
                    .unwrap_or(Value::Null),
                html_link: event.get("htmlLink").cloned().unwrap_or(Value::Null),
                recurring_event_id: event
                    .get("recurringEventId")
                    .cloned()
                    .unwrap_or(Value::Null),
            }
        })
        .collect();

    let out = ListEventsOut {
        count: events.len(),
        events,
        next_page_token: data.get("nextPageToken").cloned().unwrap_or(Value::Null),
    };
    to_pretty_json(&out)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CreateEventArgs {
    #[serde(default = "default_primary")]
    calendar_id: String,
    summary: String,
    description: Option<String>,
    location: Option<String>,
    start: EventDateTime,
    end: EventDateTime,
    attendees: Option<Vec<EventAttendee>>,
    #[serde(default)]
    send_updates: SendUpdates,
    #[serde(default)]
    conference_data: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CreateEventBody<'a> {
    summary: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    location: Option<&'a str>,
    start: &'a EventDateTime,
    end: &'a EventDateTime,
    #[serde(skip_serializing_if = "Option::is_none")]
    attendees: Option<&'a [EventAttendee]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    conference_data: Option<Value>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CreateEventOut {
    success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    start: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    end: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    html_link: Option<Value>,
    hangout_link: Value,
    attendees: usize,
    message: String,
}

pub async fn create_event(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: CreateEventArgs = parse_args(args)?;
    util::validate_resource_id("calendarId", &parsed.calendar_id)?;
    parsed.start.validate()?;
    parsed.end.validate()?;

    let client = ctx.client().await?;
    eprintln!(
        "Creating event \"{}\" on calendar {}",
        parsed.summary, parsed.calendar_id
    );

    let conference_data = parsed.conference_data.then(|| {
        serde_json::json!({
            "createRequest": {
                "requestId": format!("mcp-{}", util::uuid_v4()),
                "conferenceSolutionKey": { "type": "hangoutsMeet" },
            }
        })
    });

    let body = serde_json::to_value(CreateEventBody {
        summary: &parsed.summary,
        description: parsed.description.as_deref(),
        location: parsed.location.as_deref(),
        start: &parsed.start,
        end: &parsed.end,
        attendees: parsed.attendees.as_deref(),
        conference_data,
    })
    .map_err(|err| Error::User(format!("Failed to encode event body: {err}")))?;

    let mut query = vec![("sendUpdates", parsed.send_updates.as_str().to_string())];
    if parsed.conference_data {
        query.push(("conferenceDataVersion", "1".to_string()));
    }

    let path = format!("calendars/{}/events", util::seg(&parsed.calendar_id));
    let event = client
        .send_json(Method::POST, Api::Calendar, &path, &query, Some(&body))
        .await
        .map_err(|err| {
            let msg = api_error_message(&err);
            eprintln!("Error creating event: {msg}");
            if matches!(err, Error::Auth(_) | Error::User(_)) {
                return err;
            }
            match err.code() {
                Some(404) => Error::User(format!("Calendar not found (ID: {}).", parsed.calendar_id)),
                Some(403) => Error::User(
                    "Permission denied. Confirm the calendar.events scope was granted.".to_string(),
                ),
                Some(400) => Error::User(format!(
                    "Calendar rejected the event: {msg}. Check that start/end formats are valid RFC3339."
                )),
                _ => Error::User(format!("Failed to create event: {msg}")),
            }
        })?;

    let summary_str = event.get("summary").and_then(Value::as_str).unwrap_or("");
    let attendee_count = event
        .get("attendees")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);

    let out = CreateEventOut {
        success: true,
        id: event.get("id").cloned(),
        summary: event.get("summary").cloned(),
        start: event.get("start").cloned(),
        end: event.get("end").cloned(),
        html_link: event.get("htmlLink").cloned(),
        hangout_link: event.get("hangoutLink").cloned().unwrap_or(Value::Null),
        attendees: attendee_count,
        message: format!("Event \"{summary_str}\" created."),
    };
    to_pretty_json(&out)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct UpdateEventArgs {
    #[serde(default = "default_primary")]
    calendar_id: String,
    event_id: String,
    summary: Option<String>,
    description: Option<String>,
    location: Option<String>,
    start: Option<EventDateTime>,
    end: Option<EventDateTime>,
    attendees: Option<Vec<EventAttendee>>,
    #[serde(default)]
    send_updates: SendUpdates,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdateEventBody<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    location: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    start: Option<&'a EventDateTime>,
    #[serde(skip_serializing_if = "Option::is_none")]
    end: Option<&'a EventDateTime>,
    #[serde(skip_serializing_if = "Option::is_none")]
    attendees: Option<&'a [EventAttendee]>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdateEventOut {
    success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    start: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    end: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    html_link: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    updated: Option<Value>,
    message: String,
}

pub async fn update_event(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: UpdateEventArgs = parse_args(args)?;
    util::validate_resource_id("calendarId", &parsed.calendar_id)?;
    util::validate_resource_id("eventId", &parsed.event_id)?;
    if let Some(ref start) = parsed.start {
        start.validate()?;
    }
    if let Some(ref end) = parsed.end {
        end.validate()?;
    }

    if parsed.summary.is_none()
        && parsed.description.is_none()
        && parsed.location.is_none()
        && parsed.start.is_none()
        && parsed.end.is_none()
        && parsed.attendees.is_none()
    {
        return Err(Error::User(
            "No fields provided to update. Pass at least one of summary, description, location, start, end, or attendees."
                .to_string(),
        ));
    }

    let client = ctx.client().await?;
    eprintln!(
        "Patching event {} on calendar {}",
        parsed.event_id, parsed.calendar_id
    );

    let body = serde_json::to_value(UpdateEventBody {
        summary: parsed.summary.as_deref(),
        description: parsed.description.as_deref(),
        location: parsed.location.as_deref(),
        start: parsed.start.as_ref(),
        end: parsed.end.as_ref(),
        attendees: parsed.attendees.as_deref(),
    })
    .map_err(|err| Error::User(format!("Failed to encode update body: {err}")))?;

    let query = [("sendUpdates", parsed.send_updates.as_str().to_string())];
    let path = format!(
        "calendars/{}/events/{}",
        util::seg(&parsed.calendar_id),
        util::seg(&parsed.event_id)
    );
    let event = client
        .send_json(Method::PATCH, Api::Calendar, &path, &query, Some(&body))
        .await
        .map_err(|err| {
            let msg = api_error_message(&err);
            eprintln!("Error updating event: {msg}");
            if matches!(err, Error::Auth(_) | Error::User(_)) {
                return err;
            }
            match err.code() {
                Some(404) => Error::User(format!(
                    "Event not found: {} on calendar {}.",
                    parsed.event_id, parsed.calendar_id
                )),
                Some(403) => Error::User(
                    "Permission denied. Confirm the calendar.events scope was granted.".to_string(),
                ),
                Some(400) => Error::User(format!("Calendar rejected the update: {msg}.")),
                _ => Error::User(format!("Failed to update event: {msg}")),
            }
        })?;

    let id_str = event.get("id").and_then(Value::as_str).unwrap_or("");
    let out = UpdateEventOut {
        success: true,
        id: event.get("id").cloned(),
        summary: event.get("summary").cloned(),
        start: event.get("start").cloned(),
        end: event.get("end").cloned(),
        html_link: event.get("htmlLink").cloned(),
        updated: event.get("updated").cloned(),
        message: format!("Event {id_str} updated."),
    };
    to_pretty_json(&out)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct DeleteEventArgs {
    #[serde(default = "default_primary")]
    calendar_id: String,
    event_id: String,
    #[serde(default)]
    send_updates: SendUpdates,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DeleteEventOut<'a> {
    success: bool,
    event_id: &'a str,
    calendar_id: &'a str,
    message: String,
}

pub async fn delete_event(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: DeleteEventArgs = parse_args(args)?;
    util::validate_resource_id("calendarId", &parsed.calendar_id)?;
    util::validate_resource_id("eventId", &parsed.event_id)?;

    let client = ctx.client().await?;
    eprintln!(
        "Deleting event {} from calendar {}",
        parsed.event_id, parsed.calendar_id
    );

    let query = [("sendUpdates", parsed.send_updates.as_str().to_string())];
    let path = format!(
        "calendars/{}/events/{}",
        util::seg(&parsed.calendar_id),
        util::seg(&parsed.event_id)
    );
    client
        .send_json(Method::DELETE, Api::Calendar, &path, &query, None)
        .await
        .map_err(|err| {
            let msg = api_error_message(&err);
            eprintln!("Error deleting event: {msg}");
            if matches!(err, Error::Auth(_) | Error::User(_)) {
                return err;
            }
            match err.code() {
                Some(404) => Error::User(format!("Event not found: {}.", parsed.event_id)),
                Some(410) => Error::User(format!("Event {} was already deleted.", parsed.event_id)),
                Some(403) => Error::User(
                    "Permission denied. Confirm the calendar.events scope was granted.".to_string(),
                ),
                _ => Error::User(format!("Failed to delete event: {msg}")),
            }
        })?;

    let out = DeleteEventOut {
        success: true,
        event_id: &parsed.event_id,
        calendar_id: &parsed.calendar_id,
        message: format!(
            "Event {} deleted from calendar {}.",
            parsed.event_id, parsed.calendar_id
        ),
    };
    to_pretty_json(&out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::google::{Endpoints, GoogleClient};
    use serde_json::json;
    use wiremock::matchers::{
        body_json, body_partial_json, header, method, path, query_param, query_param_is_missing,
    };
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn mock_ctx(server: &MockServer) -> Ctx {
        Ctx::with_token(Endpoints::mock(&server.uri()), "test-token")
    }

    #[tokio::test]
    async fn list_events_defaults_and_mapping() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/calendar/v3/calendars/primary/events"))
            .and(header("authorization", "Bearer test-token"))
            .and(query_param("maxResults", "25"))
            .and(query_param("singleEvents", "true"))
            .and(query_param("orderBy", "startTime"))
            .and(query_param("timeMin", "2026-04-10T00:00:00Z"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "items": [
                    {
                        "id": "evt_1",
                        "status": "confirmed",
                        "summary": "Standup",
                        "start": { "dateTime": "2026-04-10T09:00:00Z" },
                        "end": { "dateTime": "2026-04-10T09:30:00Z" },
                        "attendees": [
                            { "email": "alice@example.com", "responseStatus": "accepted" },
                            { "email": "bob@example.com", "responseStatus": "tentative", "optional": true }
                        ],
                        "organizer": { "email": "org@example.com" },
                        "htmlLink": "https://calendar.example.com/event/evt_1"
                    }
                ],
                "nextPageToken": "page2"
            })))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = list_events(&ctx, json!({ "timeMin": "2026-04-10T00:00:00Z" }))
            .await
            .expect("list_events succeeds");
        let parsed: Value = serde_json::from_str(&res).expect("valid JSON");

        assert_eq!(parsed["count"], 1);
        assert_eq!(parsed["nextPageToken"], "page2");
        assert_eq!(parsed["events"][0]["id"], "evt_1");
        assert_eq!(parsed["events"][0]["description"], Value::Null);
        assert_eq!(parsed["events"][0]["location"], Value::Null);
        assert_eq!(parsed["events"][0]["organizer"], "org@example.com");
        assert_eq!(parsed["events"][0]["attendees"][0]["optional"], false);
        assert_eq!(parsed["events"][0]["attendees"][1]["optional"], true);
        assert_eq!(parsed["events"][0]["recurringEventId"], Value::Null);
    }

    #[tokio::test]
    async fn list_events_single_events_false_omits_order_by_and_encodes_calendar_id() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/calendar/v3/calendars/team%2B1%40example.com/events"))
            .and(query_param("singleEvents", "false"))
            .and(query_param("q", "review"))
            .and(query_param_is_missing("orderBy"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "items": [] })))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = list_events(
            &ctx,
            json!({
                "calendarId": "team+1@example.com",
                "singleEvents": false,
                "q": "review"
            }),
        )
        .await
        .expect("list_events succeeds");
        let parsed: Value = serde_json::from_str(&res).expect("valid JSON");
        assert_eq!(parsed["count"], 0);
        assert_eq!(parsed["nextPageToken"], Value::Null);
    }

    #[tokio::test]
    async fn list_events_validation_and_error_mapping() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        let err = list_events(&ctx, json!({ "maxResults": 0 }))
            .await
            .expect_err("maxResults 0 fails");
        assert!(matches!(err, Error::User(_)));

        let err = list_events(&ctx, json!({ "unknown": true }))
            .await
            .expect_err("unknown field fails");
        assert!(matches!(err, Error::User(_)));

        Mock::given(method("GET"))
            .and(path("/calendar/v3/calendars/missing/events"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "code": 404, "message": "Not Found" }
            })))
            .mount(&server)
            .await;

        let err = list_events(&ctx, json!({ "calendarId": "missing" }))
            .await
            .expect_err("404 maps to UserError");
        assert_eq!(err.to_string(), "Calendar not found (ID: missing).");
    }

    #[tokio::test]
    async fn create_event_with_conference_data() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/calendar/v3/calendars/primary/events"))
            .and(query_param("sendUpdates", "all"))
            .and(query_param("conferenceDataVersion", "1"))
            .and(body_partial_json(json!({
                "summary": "Sync",
                "start": { "dateTime": "2026-04-15T14:00:00Z" },
                "end": { "dateTime": "2026-04-15T15:00:00Z" },
                "attendees": [{ "email": "alice@example.com" }],
                "conferenceData": {
                    "createRequest": {
                        "conferenceSolutionKey": { "type": "hangoutsMeet" }
                    }
                }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "evt_new",
                "summary": "Sync",
                "start": { "dateTime": "2026-04-15T14:00:00Z" },
                "end": { "dateTime": "2026-04-15T15:00:00Z" },
                "htmlLink": "https://calendar.example.com/event/evt_new",
                "hangoutLink": "https://meet.example.com/abc-defg-hij",
                "attendees": [{ "email": "alice@example.com" }]
            })))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = create_event(
            &ctx,
            json!({
                "summary": "Sync",
                "start": { "dateTime": "2026-04-15T14:00:00Z" },
                "end": { "dateTime": "2026-04-15T15:00:00Z" },
                "attendees": [{ "email": "alice@example.com" }],
                "sendUpdates": "all",
                "conferenceData": true
            }),
        )
        .await
        .expect("create_event succeeds");
        let parsed: Value = serde_json::from_str(&res).expect("valid JSON");
        assert_eq!(parsed["success"], true);
        assert_eq!(parsed["id"], "evt_new");
        assert_eq!(
            parsed["hangoutLink"],
            "https://meet.example.com/abc-defg-hij"
        );
        assert_eq!(parsed["attendees"], 1);
        assert_eq!(parsed["message"], "Event \"Sync\" created.");
    }

    #[tokio::test]
    async fn create_event_all_day_and_error_mapping() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/calendar/v3/calendars/primary/events"))
            .and(query_param("sendUpdates", "none"))
            .and(query_param_is_missing("conferenceDataVersion"))
            .and(body_json(json!({
                "summary": "Holiday",
                "start": { "date": "2026-05-01" },
                "end": { "date": "2026-05-02" }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "evt_allday",
                "summary": "Holiday",
                "start": { "date": "2026-05-01" },
                "end": { "date": "2026-05-02" },
                "htmlLink": "https://calendar.example.com/event/evt_allday"
            })))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = create_event(
            &ctx,
            json!({
                "summary": "Holiday",
                "start": { "date": "2026-05-01" },
                "end": { "date": "2026-05-02" }
            }),
        )
        .await
        .expect("all-day event succeeds");
        let parsed: Value = serde_json::from_str(&res).expect("valid JSON");
        assert_eq!(parsed["hangoutLink"], Value::Null);
        assert_eq!(parsed["attendees"], 0);

        let err = create_event(
            &ctx,
            json!({
                "summary": "Bad",
                "start": { "timeZone": "UTC" },
                "end": { "date": "2026-04-16" }
            }),
        )
        .await
        .expect_err("missing dateTime and date fails");
        assert!(matches!(err, Error::User(_)));

        Mock::given(method("POST"))
            .and(path("/calendar/v3/calendars/badcal/events"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": { "code": 400, "message": "Bad Request" }
            })))
            .mount(&server)
            .await;

        let err = create_event(
            &ctx,
            json!({
                "calendarId": "badcal",
                "summary": "Bad",
                "start": { "date": "invalid" },
                "end": { "date": "invalid" }
            }),
        )
        .await
        .expect_err("400 maps to UserError");
        assert_eq!(
            err.to_string(),
            "Calendar rejected the event: Bad Request. Check that start/end formats are valid RFC3339."
        );
    }

    #[tokio::test]
    async fn update_event_patches_only_provided_fields() {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .and(path("/calendar/v3/calendars/primary/events/evt_1"))
            .and(query_param("sendUpdates", "none"))
            .and(body_json(json!({
                "summary": "Updated Title",
                "location": "Room 42"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "evt_1",
                "summary": "Updated Title",
                "start": { "date": "2026-04-15" },
                "end": { "date": "2026-04-16" },
                "htmlLink": "https://calendar.example.com/event/evt_1",
                "updated": "2026-04-10T12:00:00Z"
            })))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = update_event(
            &ctx,
            json!({
                "eventId": "evt_1",
                "summary": "Updated Title",
                "location": "Room 42"
            }),
        )
        .await
        .expect("update_event succeeds");
        let parsed: Value = serde_json::from_str(&res).expect("valid JSON");
        assert_eq!(parsed["success"], true);
        assert_eq!(parsed["message"], "Event evt_1 updated.");

        let err = update_event(&ctx, json!({ "eventId": "evt_1" }))
            .await
            .expect_err("empty patch fails");
        assert!(err.to_string().starts_with("No fields provided to update."));
    }

    #[tokio::test]
    async fn delete_event_handles_204_and_410() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/calendar/v3/calendars/primary/events/evt_del"))
            .and(query_param("sendUpdates", "externalOnly"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = delete_event(
            &ctx,
            json!({
                "eventId": "evt_del",
                "sendUpdates": "externalOnly"
            }),
        )
        .await
        .expect("delete_event succeeds on 204");
        let parsed: Value = serde_json::from_str(&res).expect("valid JSON");
        assert_eq!(parsed["success"], true);
        assert_eq!(parsed["eventId"], "evt_del");
        assert_eq!(parsed["calendarId"], "primary");
        assert_eq!(
            parsed["message"],
            "Event evt_del deleted from calendar primary."
        );

        Mock::given(method("DELETE"))
            .and(path("/calendar/v3/calendars/primary/events/evt_gone"))
            .respond_with(ResponseTemplate::new(410).set_body_json(json!({
                "error": { "code": 410, "message": "Resource has been deleted" }
            })))
            .mount(&server)
            .await;

        let err = delete_event(&ctx, json!({ "eventId": "evt_gone" }))
            .await
            .expect_err("410 fails");
        assert_eq!(err.to_string(), "Event evt_gone was already deleted.");
    }

    #[tokio::test]
    async fn calendar_rejects_empty_and_dot_segment_ids() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        for bad in ["", ".", ".."] {
            assert!(matches!(
                delete_event(
                    &ctx,
                    json!({ "calendarId": "team@group.calendar.google.com", "eventId": bad })
                )
                .await
                .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                update_event(&ctx, json!({ "eventId": bad, "summary": "x" }))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                list_events(&ctx, json!({ "calendarId": bad }))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
        }
    }

    #[tokio::test]
    async fn calendar_tools_propagate_auth_errors_without_rewrapping() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "stale-tok",
                "expires_in": 3600
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": "unauthorized_client",
                "error_description": "Client is not authorized"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/calendar/v3/calendars/primary/events"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "error": { "code": 401, "message": "Invalid Credentials" }
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/calendar/v3/calendars/primary/events"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "error": { "code": 401, "message": "Invalid Credentials" }
            })))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/calendar/v3/calendars/primary/events/evt_1"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "error": { "code": 401, "message": "Invalid Credentials" }
            })))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/calendar/v3/calendars/primary/events/evt_1"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "error": { "code": 401, "message": "Invalid Credentials" }
            })))
            .mount(&server)
            .await;

        let endpoints = Endpoints::mock(&server.uri());
        let auth = std::sync::Arc::new(crate::auth::Auth::from_refresh_credentials(
            "cid",
            "csec",
            "rt-auth",
            endpoints.oauth_token.clone(),
        ));
        let client = GoogleClient::new(auth, endpoints.clone());
        let ctx = Ctx::new(endpoints);
        let _ = ctx.client.set(client);

        let err_list = list_events(&ctx, json!({})).await.unwrap_err();
        assert!(matches!(err_list, Error::Auth(_)));

        let err_create = create_event(
            &ctx,
            json!({
                "summary": "Sync",
                "start": { "date": "2026-05-01" },
                "end": { "date": "2026-05-02" }
            }),
        )
        .await
        .unwrap_err();
        assert!(matches!(err_create, Error::Auth(_)));

        let err_update = update_event(&ctx, json!({ "eventId": "evt_1", "summary": "Updated" }))
            .await
            .unwrap_err();
        assert!(matches!(err_update, Error::Auth(_)));

        let err_delete = delete_event(&ctx, json!({ "eventId": "evt_1" }))
            .await
            .unwrap_err();
        assert!(matches!(err_delete, Error::Auth(_)));
    }

    #[tokio::test]
    async fn calendar_tools_propagate_revoked_token_user_error_without_rewrapping() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "stale-tok",
                "expires_in": 3600
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": "invalid_grant",
                "error_description": "Token has been expired or revoked."
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/calendar/v3/calendars/primary/events"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "error": { "code": 401, "message": "Invalid Credentials" }
            })))
            .mount(&server)
            .await;

        let endpoints = Endpoints::mock(&server.uri());
        let auth = std::sync::Arc::new(crate::auth::Auth::from_refresh_credentials(
            "cid",
            "csec",
            "rt-revoked",
            endpoints.oauth_token.clone(),
        ));
        let client = GoogleClient::new(auth, endpoints.clone());
        let ctx = Ctx::new(endpoints);
        let _ = ctx.client.set(client);

        let err_list = list_events(&ctx, json!({})).await.unwrap_err();
        assert!(matches!(err_list, Error::User(_)));
        assert!(err_list
            .to_string()
            .starts_with("Google OAuth token refresh failed"));

        let err_create = create_event(
            &ctx,
            json!({
                "summary": "Sync",
                "start": { "date": "2026-05-01" },
                "end": { "date": "2026-05-02" }
            }),
        )
        .await
        .unwrap_err();
        assert!(matches!(err_create, Error::User(_)));
        assert!(err_create
            .to_string()
            .starts_with("Google OAuth token refresh failed"));

        let err_update = update_event(&ctx, json!({ "eventId": "evt_1", "summary": "Updated" }))
            .await
            .unwrap_err();
        assert!(matches!(err_update, Error::User(_)));
        assert!(err_update
            .to_string()
            .starts_with("Google OAuth token refresh failed"));

        let err_delete = delete_event(&ctx, json!({ "eventId": "evt_1" }))
            .await
            .unwrap_err();
        assert!(matches!(err_delete, Error::User(_)));
        assert!(err_delete
            .to_string()
            .starts_with("Google OAuth token refresh failed"));
    }
}
