use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result, anyhow};
use chrono::NaiveDate;
use futures::future::{BoxFuture, FutureExt, Shared};
use gcp_auth::{CustomServiceAccount, TokenProvider};
use jluszcz_rust_utils::{query, ssm};
use log::{debug, info, warn};
use reqwest::{Client, Response, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

use crate::ai::BedrockSummarizer;
use crate::summary::{AlertSummary, LinePrefixMode, ai_summary};
use crate::types::{Alert, Alerts};
use crate::{Line, canonical_line, should_sync_alert};

const CAL_API: &str = "https://www.googleapis.com/calendar/v3/calendars";
const SCOPES: &[&str] = &["https://www.googleapis.com/auth/calendar.events"];

pub enum CalendarConfig {
    Single(String),
    PerLine {
        map: HashMap<Line, String>,
        default: String,
    },
}

pub struct CalendarClient {
    token_provider: Arc<dyn TokenProvider>,
    config: CalendarConfig,
    /// The shared client: tuned timeouts, gzip, and a connection pool reused
    /// across the whole process, rather than a bare `Client::new()`.
    client: &'static Client,
    summarizer: Option<BedrockSummarizer>,
}

#[derive(Debug, Deserialize)]
struct EventList {
    #[serde(default)]
    items: Vec<CalendarEvent>,
    #[serde(rename = "nextPageToken")]
    next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CalendarEvent {
    id: String,
    start: Option<EventStart>,
    #[serde(rename = "extendedProperties")]
    extended_properties: Option<ExtendedProperties>,
}

#[derive(Debug, Deserialize)]
struct EventStart {
    /// Set only on all-day events; timed ones carry `dateTime` instead.
    date: Option<NaiveDate>,
}

#[derive(Debug, Deserialize)]
struct ExtendedProperties {
    private: Option<HashMap<String, String>>,
}

impl CalendarEvent {
    fn get_private_property(&self, key: &str) -> Option<&str> {
        self.extended_properties
            .as_ref()?
            .private
            .as_ref()?
            .get(key)
            .map(String::as_str)
    }

    fn alert_id(&self) -> Option<&str> {
        self.get_private_property("mbta_alert_id")
    }

    fn ai_summary(&self) -> Option<&str> {
        self.get_private_property("mbta_ai_summary")
    }

    fn alert_state_hash(&self) -> Option<&str> {
        self.get_private_property("mbta_alert_state_hash")
    }
}

const CALENDAR_ID_SUFFIX: &str = "@group.calendar.google.com";

fn normalize_calendar_id(id: String) -> String {
    if id.ends_with(CALENDAR_ID_SUFFIX) {
        id
    } else {
        format!("{id}{CALENDAR_ID_SUFFIX}")
    }
}

fn parse_calendar_ids(json_str: &str) -> Result<CalendarConfig> {
    let raw: HashMap<String, String> =
        serde_json::from_str(json_str).context("GOOGLE_CALENDAR_IDS is not valid JSON")?;
    let default = raw
        .get("default")
        .cloned()
        .map(normalize_calendar_id)
        .context("GOOGLE_CALENDAR_IDS must include a \"default\" key")?;
    let map = raw
        .into_iter()
        .filter(|(k, _)| k != "default")
        .map(|(k, v)| {
            let line = Line::from_name(&k)
                .with_context(|| format!("Unknown line '{k}' in GOOGLE_CALENDAR_IDS"))?;
            Ok((line, normalize_calendar_id(v)))
        })
        .collect::<Result<_>>()?;
    Ok(CalendarConfig::PerLine { map, default })
}

impl CalendarClient {
    pub async fn from_env() -> Result<Self> {
        let key_json = ssm::secret("GOOGLE_SERVICE_ACCOUNT_KEY").await?;
        let token_provider: Arc<dyn TokenProvider> =
            Arc::new(CustomServiceAccount::from_json(&key_json)?);

        let config = if let Ok(json_str) = std::env::var("GOOGLE_CALENDAR_IDS") {
            parse_calendar_ids(&json_str)?
        } else {
            let id = std::env::var("GOOGLE_CALENDAR_ID")
                .context("Either GOOGLE_CALENDAR_IDS or GOOGLE_CALENDAR_ID env var must be set")?;
            CalendarConfig::Single(normalize_calendar_id(id))
        };

        let summarizer = BedrockSummarizer::from_env().await;

        Ok(Self {
            token_provider,
            config,
            client: query::http_client()?,
            summarizer,
        })
    }

    async fn access_token(&self) -> Result<String> {
        let token = self.token_provider.token(SCOPES).await?;
        Ok(token.as_str().to_owned())
    }

    async fn send_authenticated(&self, req: reqwest::RequestBuilder) -> Result<Response> {
        let token = self.access_token().await?;
        query::send(req.bearer_auth(&token)).await
    }

    async fn list_alert_events(&self, calendar_id: &str) -> Result<Vec<CalendarEvent>> {
        let mut events = Vec::new();
        let mut page_token: Option<String> = None;
        let time_min = chrono::Utc::now().to_rfc3339();
        let events_url = format!("{CAL_API}/{calendar_id}/events");

        debug!("Listing calendar events for {calendar_id}");
        loop {
            // Refreshed per page, like send_authenticated: a long pagination can
            // outlive a token fetched once before the loop.
            let token = self.access_token().await?;
            let mut req = self.client.get(&events_url).bearer_auth(&token).query(&[
                ("privateExtendedProperty", "mbta_alert_source=true"),
                ("timeMin", &time_min),
            ]);

            if let Some(pt) = &page_token {
                req = req.query(&[("pageToken", pt.as_str())]);
            }

            let response: EventList = query::send(req).await?.json().await?;
            events.extend(response.items);

            match response.next_page_token {
                Some(pt) => page_token = Some(pt),
                None => break,
            }
        }
        info!("Listed {} calendar events for {calendar_id}", events.len());

        Ok(events)
    }

    /// Creates the alert's event under its deterministic [`event_id`], so a
    /// create whose response was lost can't leave a second event behind: a
    /// repeat is a 409, not a duplicate.
    ///
    /// A 409 also means the id was used before — an earlier run's create that
    /// did land, or an event deleted when the alert lapsed (Google keeps
    /// deleted events' ids reserved). Either way the event is overwritten in
    /// place and marked confirmed, which restores a deleted one.
    ///
    /// If that id can't be written either — Google purged the deleted event,
    /// or someone moved it to another calendar — the event is created under a
    /// Google-assigned id instead. Otherwise the alert would hit the same 409
    /// on every run and never reach the calendar.
    async fn create_event(
        &self,
        calendar_id: &str,
        alert: &Alert,
        summary: &str,
        ai_summary_raw: Option<&str>,
    ) -> Result<()> {
        let events_url = format!("{CAL_API}/{calendar_id}/events");
        let event_id = event_id(calendar_id, alert);
        let mut body = event_body(alert, summary, ai_summary_raw, eastern_today())?;
        body["id"] = json!(event_id);

        match self
            .send_authenticated(self.client.post(&events_url).json(&body))
            .await
        {
            Ok(_) => {
                info!("Created calendar event {event_id} for alert {}", alert.id);
                Ok(())
            }
            Err(e) if is_status(&e, StatusCode::CONFLICT) => {
                info!(
                    "Event {event_id} for alert {} already exists; restoring it",
                    alert.id
                );
                body["status"] = json!("confirmed");
                let event_url = format!("{events_url}/{event_id}");

                match self
                    .send_authenticated(self.client.put(&event_url).json(&body))
                    .await
                {
                    Err(e) if already_gone(&e) => {
                        warn!("Event {event_id} can't be restored ({e:#}); creating a new one");
                        if let Some(fields) = body.as_object_mut() {
                            fields.remove("id");
                        }
                        self.send_authenticated(self.client.post(&events_url).json(&body))
                            .await?;
                        Ok(())
                    }
                    result => result.map(|_| ()),
                }
            }
            Err(e) => Err(e),
        }
    }

    async fn update_event(
        &self,
        calendar_id: &str,
        event_id: &str,
        alert: &Alert,
        summary: &str,
        ai_summary_raw: Option<&str>,
    ) -> Result<()> {
        let event_url = format!("{CAL_API}/{calendar_id}/events/{event_id}");
        let body = event_body(alert, summary, ai_summary_raw, eastern_today())?;
        self.send_authenticated(self.client.put(&event_url).json(&body))
            .await?;
        info!("Updated calendar event {event_id} for alert {}", alert.id);
        Ok(())
    }

    async fn delete_event(&self, calendar_id: &str, event_id: &str) -> Result<()> {
        let event_url = format!("{CAL_API}/{calendar_id}/events/{event_id}");
        match self
            .send_authenticated(self.client.delete(&event_url))
            .await
        {
            Err(e) if already_gone(&e) => info!("Calendar event {event_id} was already deleted"),
            result => {
                result?;
                info!("Deleted calendar event {event_id}");
            }
        }
        Ok(())
    }
}

fn calendar_ids_for_alert<'a>(alert: &Alert, config: &'a CalendarConfig) -> Vec<&'a str> {
    match config {
        CalendarConfig::Single(id) => vec![id.as_str()],
        CalendarConfig::PerLine { map, default } => {
            let mut ids: HashSet<&str> = HashSet::new();
            let mut found_any_route = false;

            for entity in &alert.attributes.informed_entity {
                let Some(route) = &entity.route else {
                    continue;
                };
                found_any_route = true;
                match canonical_line(route) {
                    Some(line) => {
                        if let Some(id) = map.get(&line) {
                            ids.insert(id.as_str());
                        } else {
                            warn!(
                                "Alert {}: line '{}' not in GOOGLE_CALENDAR_IDS, using default",
                                alert.id,
                                line.name()
                            );
                            ids.insert(default.as_str());
                        }
                    }
                    None => {
                        warn!(
                            "Alert {}: unknown route '{}', using default",
                            alert.id, route
                        );
                        ids.insert(default.as_str());
                    }
                }
            }

            if !found_any_route {
                warn!(
                    "Alert {}: no route information found, using default calendar",
                    alert.id
                );
                ids.insert(default.as_str());
            }

            ids.into_iter().collect()
        }
    }
}

/// Resolves each alert's target calendars once, keyed by alert id.
///
/// Doing this per (alert, calendar) pair instead re-runs the route lookup — and
/// re-fires its "unknown route" / "no route information" warnings — once for
/// every configured calendar.
fn calendar_ids_by_alert<'a, 'c>(
    alerts: &[&'a Alert],
    config: &'c CalendarConfig,
) -> HashMap<&'a str, Vec<&'c str>> {
    alerts
        .iter()
        .map(|alert| (alert.id.as_str(), calendar_ids_for_alert(alert, config)))
        .collect()
}

/// The id an alert's event is created under in `calendar_id`.
///
/// Google accepts only base32hex characters (`0-9`, `a-v`), 5 to 1024 of
/// them. Hex-encoding keeps any calendar and alert id valid, since hex is a
/// subset of base32hex.
///
/// The calendar is part of the id because one alert can land in several
/// calendars, and Google may reserve an event id beyond the calendar that used
/// it; a shared id would then 409 in every calendar after the first. Calendar
/// ids run to tens of characters, so the hex stays far below the 1024 limit.
fn event_id(calendar_id: &str, alert: &Alert) -> String {
    format!("mbta{}{}", hex(calendar_id), hex(&alert.id))
}

fn hex(s: &str) -> String {
    s.bytes().map(|b| format!("{b:02x}")).collect()
}

fn is_status(error: &anyhow::Error, status: StatusCode) -> bool {
    error
        .downcast_ref::<query::HttpError>()
        .is_some_and(|e| e.status == status)
}

pub async fn sync_alerts(alerts: &Alerts, cal: &CalendarClient) -> Result<()> {
    let calendar_ids: HashSet<&str> = match &cal.config {
        CalendarConfig::Single(id) => std::iter::once(id.as_str()).collect(),
        CalendarConfig::PerLine { map, default } => map
            .values()
            .map(String::as_str)
            .chain(std::iter::once(default.as_str()))
            .collect(),
    };

    let sync_alerts: Vec<&Alert> = alerts
        .data
        .iter()
        .filter(|a| {
            if !should_sync_alert(a) {
                debug!(
                    "Skipping station issue alert {}: {}",
                    a.id, a.attributes.effect
                );
                false
            } else {
                true
            }
        })
        .collect();

    let ids_by_alert = calendar_ids_by_alert(&sync_alerts, &cal.config);

    let summaries = SharedSummaries::new(&sync_alerts, |alert| {
        ai_summary(cal.summarizer.as_ref(), alert).boxed()
    });
    let summaries = &summaries;

    let tasks = calendar_ids.into_iter().map(|calendar_id| {
        let cal_alerts: Vec<&Alert> = sync_alerts
            .iter()
            .copied()
            .filter(|a| {
                ids_by_alert
                    .get(a.id.as_str())
                    .is_some_and(|ids| ids.contains(&calendar_id))
            })
            .collect();
        async move {
            (
                calendar_id,
                sync_calendar(cal, calendar_id, &cal_alerts, summaries).await,
            )
        }
    });

    // Every calendar runs to completion: one failing (a revoked share, say)
    // shouldn't cancel the others partway through their writes.
    let failures: Vec<String> = futures::future::join_all(tasks)
        .await
        .into_iter()
        .filter_map(|(calendar_id, result)| {
            result.err().map(|e| {
                warn!("Sync failed for calendar {calendar_id}: {e:#}");
                calendar_id.to_owned()
            })
        })
        .collect();

    if failures.is_empty() {
        Ok(())
    } else {
        Err(anyhow!(
            "Sync failed for {} calendar(s): {}",
            failures.len(),
            failures.join(", ")
        ))
    }
}

fn line_prefix_for_alert(
    alert: &Alert,
    calendar_id: &str,
    config: &CalendarConfig,
) -> LinePrefixMode {
    let CalendarConfig::PerLine { map, .. } = config else {
        return LinePrefixMode::Include;
    };
    for entity in &alert.attributes.informed_entity {
        let Some(route) = &entity.route else { continue };
        if let Some(line) = canonical_line(route)
            && map.get(&line).map(String::as_str) == Some(calendar_id)
        {
            return LinePrefixMode::Omit;
        }
    }
    LinePrefixMode::Include
}

/// One run's AI titles, each requested at most once however many calendars the
/// alert is on.
///
/// Calendars sync concurrently, so what they share is the pending call rather
/// than its result: a second calendar asking mid-call waits for the first's.
/// The call starts when a calendar first asks, so an alert that needs no write
/// costs none.
///
/// A failed call is shared too. Retrying it per calendar would spend another
/// timeout of the Lambda's budget on a model that just failed, and the next run
/// retries anyway because the event has no AI title.
struct SharedSummaries<'a> {
    by_alert_id: HashMap<&'a str, Shared<BoxFuture<'a, Option<String>>>>,
}

impl<'a> SharedSummaries<'a> {
    fn new(
        alerts: &[&'a Alert],
        summarize: impl Fn(&'a Alert) -> BoxFuture<'a, Option<String>>,
    ) -> Self {
        Self {
            by_alert_id: alerts
                .iter()
                .map(|alert| (alert.id.as_str(), summarize(alert).shared()))
                .collect(),
        }
    }

    /// Only the AI title is shared; the line prefix differs by calendar.
    async fn get(&self, alert: &Alert, line_prefix: LinePrefixMode) -> AlertSummary {
        let raw = match self.by_alert_id.get(alert.id.as_str()) {
            Some(summary) => summary.clone().await,
            None => None,
        };
        AlertSummary::new(raw, alert, line_prefix)
    }
}

/// Whether a write failed because the event no longer exists. For a delete that
/// is the outcome it wanted: a retried DELETE whose first response was lost, or
/// an event someone removed by hand.
fn already_gone(error: &anyhow::Error) -> bool {
    is_status(error, StatusCode::NOT_FOUND) || is_status(error, StatusCode::GONE)
}

/// Runs every labelled write in order, even after one fails, so a single alert
/// Google rejects can't hold back the rest of its calendar. Fails at the end,
/// naming the writes that did.
async fn run_all(writes: Vec<(String, BoxFuture<'_, Result<()>>)>) -> Result<()> {
    let mut failures = Vec::new();
    for (label, write) in writes {
        if let Err(e) = write.await {
            warn!("Failed to {label}: {e:#}");
            failures.push(label);
        }
    }

    if failures.is_empty() {
        Ok(())
    } else {
        Err(anyhow!(
            "{} write(s) failed: {}",
            failures.len(),
            failures.join(", ")
        ))
    }
}

struct ExistingEvent {
    event_id: String,
    ai_summary: Option<String>,
    state_hash: Option<String>,
    /// The first day of an all-day event, which is how `event_times` renders an
    /// alert with no known end. `None` for a timed event.
    all_day_start: Option<NaiveDate>,
}

/// Whether a Bedrock summarizer is configured for this run.
///
/// Without one, no sync will ever populate `mbta_ai_summary`, so requiring it
/// before skipping an unchanged event rewrites every event on every run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AiSummaries {
    Enabled,
    Disabled,
}

impl AiSummaries {
    fn required(self) -> bool {
        self == Self::Enabled
    }
}

struct SyncPlan<'a> {
    to_create: Vec<&'a Alert>,
    to_update: Vec<(String, &'a Alert)>, // (event_id, alert)
    to_delete: Vec<String>,              // event_id
}

fn plan_calendar_sync<'a>(
    existing_by_alert_id: &HashMap<String, ExistingEvent>,
    alerts: &[&'a Alert],
    ai_summaries: AiSummaries,
    today: NaiveDate,
) -> SyncPlan<'a> {
    let mut to_create = Vec::new();
    let mut to_update = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for alert in alerts {
        let current_hash = event_state_hash(alert);
        match existing_by_alert_id.get(&alert.id) {
            Some(ExistingEvent {
                ai_summary,
                state_hash: Some(cached_hash),
                ..
            }) if *cached_hash == current_hash
                && (!ai_summaries.required() || ai_summary.is_some()) =>
            {
                // Event exists and is already up-to-date; no write needed.
            }
            Some(ExistingEvent { event_id, .. }) => {
                to_update.push((event_id.clone(), *alert));
            }
            None => {
                to_create.push(*alert);
            }
        }
        seen.insert(alert.id.clone());
    }

    let to_delete = existing_by_alert_id
        .iter()
        .filter(|(alert_id, _)| !seen.contains(*alert_id))
        // An alert with no known end is over once it is withdrawn, so its event
        // stays as the record of the days it covered. One that never started
        // has nothing to record.
        .filter(|(_, existing)| existing.all_day_start.is_none_or(|start| start > today))
        .map(|(_, existing)| existing.event_id.clone())
        .collect();

    SyncPlan {
        to_create,
        to_update,
        to_delete,
    }
}

async fn sync_calendar(
    cal: &CalendarClient,
    calendar_id: &str,
    alerts: &[&Alert],
    summaries: &SharedSummaries<'_>,
) -> Result<()> {
    let existing = cal.list_alert_events(calendar_id).await?;

    let mut existing_by_alert_id: HashMap<String, ExistingEvent> = HashMap::new();
    for event in &existing {
        if let Some(alert_id) = event.alert_id() {
            existing_by_alert_id.insert(
                alert_id.to_owned(),
                ExistingEvent {
                    event_id: event.id.clone(),
                    ai_summary: event.ai_summary().map(str::to_owned),
                    state_hash: event.alert_state_hash().map(str::to_owned),
                    all_day_start: event.start.as_ref().and_then(|start| start.date),
                },
            );
        }
    }

    let ai_summaries = if cal.summarizer.is_some() {
        AiSummaries::Enabled
    } else {
        AiSummaries::Disabled
    };

    let plan = plan_calendar_sync(&existing_by_alert_id, alerts, ai_summaries, eastern_today());

    let mut writes: Vec<(String, BoxFuture<'_, Result<()>>)> = Vec::new();

    for alert in plan.to_create {
        let write = async move {
            let line_prefix = line_prefix_for_alert(alert, calendar_id, &cal.config);
            let summary = summaries.get(alert, line_prefix).await;
            cal.create_event(calendar_id, alert, &summary.display, summary.raw.as_deref())
                .await
        };
        writes.push((format!("create alert {}", alert.id), write.boxed()));
    }

    for (event_id, alert) in &plan.to_update {
        let write = async move {
            let line_prefix = line_prefix_for_alert(alert, calendar_id, &cal.config);
            let summary = summaries.get(alert, line_prefix).await;
            cal.update_event(
                calendar_id,
                event_id,
                alert,
                &summary.display,
                summary.raw.as_deref(),
            )
            .await
        };
        writes.push((format!("update alert {}", alert.id), write.boxed()));
    }

    for event_id in &plan.to_delete {
        writes.push((
            format!("delete event {event_id}"),
            cal.delete_event(calendar_id, event_id).boxed(),
        ));
    }

    run_all(writes).await
}

/// Alerts are Eastern-time events; the UTC date would roll to tomorrow after
/// ~7-8pm ET.
fn eastern_today() -> NaiveDate {
    chrono::Utc::now()
        .with_timezone(&chrono_tz::America::New_York)
        .date_naive()
}

fn next_date(date: &str) -> Result<String> {
    let parsed = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
        .with_context(|| format!("Failed to parse date {date:?} as %Y-%m-%d"))?;
    Ok((parsed + chrono::Duration::days(1))
        .format("%Y-%m-%d")
        .to_string())
}

fn event_times(start: Option<&str>, end: Option<&str>, today: NaiveDate) -> Result<(Value, Value)> {
    match (start, end) {
        (Some(s), Some(e)) => Ok((
            json!({ "dateTime": s, "timeZone": "America/New_York" }),
            json!({ "dateTime": e, "timeZone": "America/New_York" }),
        )),
        (Some(s), None) => {
            // Open-ended alert: all-day event from the start date through today
            // (end is exclusive in Google Calendar). Ending it in the past would
            // hide it from list_alert_events, whose timeMin is now, so every
            // sync would write it again and none would delete it.
            let date = s.get(..10).unwrap_or(s);
            // ISO dates order as text.
            let end = next_date(date)?.max(next_date(&today.to_string())?);
            Ok((json!({ "date": date }), json!({ "date": end })))
        }
        _ => {
            let today = today.to_string();
            let tomorrow = next_date(&today)?;
            Ok((json!({ "date": today }), json!({ "date": tomorrow })))
        }
    }
}

/// Builds the calendar event description from available alert fields.
///
/// Always includes the alert header. Appends the full description and URL
/// on separate sections when present.
fn event_description(alert: &Alert) -> String {
    let mut parts = vec![alert.attributes.header.trim().to_owned()];
    if let Some(desc) = &alert.attributes.description {
        parts.push(desc.trim().to_owned());
    }
    if let Some(url) = &alert.attributes.url {
        parts.push(url.clone());
    }
    parts.join("\n\n")
}

/// FNV-1a 64-bit hash over everything the rendered event depends on: header,
/// description, url, active period bounds, effect, and routes. Deterministic
/// across platforms and Rust versions.
///
/// Effect and routes are in here because the event *title* renders both (via
/// `effect_label` and `line_name`) and the routes also decide which calendar
/// the alert lands on — an alert can change either without its header moving.
///
/// Routes are fed in `informed_entity` order rather than sorted, because
/// `line_name` renders the *first* entity's route: a reorder changes the title,
/// so the hash has to see it. Normalizing here would trade a rare, harmless
/// rewrite for a permanently stale line name.
fn event_state_hash(alert: &Alert) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    let feed = |hash: &mut u64, s: &str| {
        for byte in s.bytes() {
            *hash ^= byte as u64;
            *hash = hash.wrapping_mul(0x100000001b3);
        }
        // separator to prevent "ab"+"c" == "a"+"bc"
        *hash ^= 0xff;
        *hash = hash.wrapping_mul(0x100000001b3);
    };
    feed(&mut hash, &alert.attributes.header);
    feed(
        &mut hash,
        alert.attributes.description.as_deref().unwrap_or(""),
    );
    feed(&mut hash, alert.attributes.url.as_deref().unwrap_or(""));
    feed(&mut hash, alert.period_start().unwrap_or(""));
    feed(&mut hash, alert.period_end().unwrap_or(""));
    feed(&mut hash, &alert.attributes.effect);

    for route in alert
        .attributes
        .informed_entity
        .iter()
        .filter_map(|entity| entity.route.as_deref())
    {
        feed(&mut hash, route);
    }

    hash.to_string()
}

fn event_body(
    alert: &Alert,
    summary: &str,
    ai_summary_raw: Option<&str>,
    today: NaiveDate,
) -> Result<Value> {
    let (start, end) = event_times(alert.period_start(), alert.period_end(), today)?;

    let mut private = serde_json::Map::new();
    private.insert("mbta_alert_source".to_owned(), json!("true"));
    private.insert("mbta_alert_id".to_owned(), json!(alert.id));
    // Always recorded: without it the next sync has nothing to compare against
    // and rewrites the event unconditionally.
    private.insert(
        "mbta_alert_state_hash".to_owned(),
        json!(event_state_hash(alert)),
    );
    if let Some(raw) = ai_summary_raw {
        private.insert("mbta_ai_summary".to_owned(), json!(raw));
    }

    Ok(json!({
        "summary": summary,
        "description": event_description(alert),
        "start": start,
        "end": end,
        "transparency": "transparent",
        "extendedProperties": {
            "private": Value::Object(private)
        }
    }))
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::summary::event_summary;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn make_alert(route: &str, effect: &str, start: Option<&str>, end: Option<&str>) -> Alert {
        Alert::builder()
            .id("alert-42")
            .description("Test description")
            .route(route)
            .effect(effect)
            .period(start, end)
            .build()
    }

    fn make_alert_no_period(route: &str, effect: &str) -> Alert {
        Alert::builder()
            .id("alert-99")
            .route(route)
            .effect(effect)
            .build()
    }

    fn day(date: &str) -> NaiveDate {
        date.parse().unwrap()
    }

    // --- event_id ---

    #[test]
    fn test_event_id_uses_only_base32hex_characters() {
        let id = event_id("cal-a", &make_alert_no_period("Red", "DELAY"));

        assert!(
            id.chars()
                .all(|c| c.is_ascii_digit() || ('a'..='v').contains(&c)),
            "{id}"
        );
        assert!((5..=1024).contains(&id.len()), "{id}");
    }

    #[test]
    fn test_event_id_is_stable_per_alert() {
        let alert = make_alert_no_period("Red", "DELAY");

        assert_eq!(event_id("cal-a", &alert), event_id("cal-a", &alert));
    }

    #[test]
    fn test_event_id_differs_between_alerts() {
        assert_ne!(
            event_id("cal-a", &make_alert("Red", "DELAY", None, None)),
            event_id("cal-a", &make_alert_no_period("Red", "DELAY"))
        );
    }

    #[test]
    fn test_event_id_differs_between_calendars() {
        let alert = make_alert_no_period("Red", "DELAY");

        assert_ne!(event_id("cal-a", &alert), event_id("cal-b", &alert));
    }

    // --- is_status ---

    fn http_error(status: StatusCode) -> anyhow::Error {
        anyhow::Error::new(query::HttpError {
            status,
            url: "https://example.com/events".parse().unwrap(),
            body: String::new(),
        })
    }

    #[test]
    fn test_status_is_recognized() {
        assert!(is_status(
            &http_error(StatusCode::CONFLICT),
            StatusCode::CONFLICT
        ));
    }

    #[test]
    fn test_other_statuses_do_not_match() {
        assert!(!is_status(
            &http_error(StatusCode::NOT_FOUND),
            StatusCode::CONFLICT
        ));
        assert!(!is_status(
            &anyhow!("transport error"),
            StatusCode::CONFLICT
        ));
    }

    #[test]
    fn test_status_is_recognized_through_context() {
        let error = http_error(StatusCode::CONFLICT).context("create_event");

        assert!(is_status(&error, StatusCode::CONFLICT));
    }

    // --- already_gone ---

    #[test]
    fn test_deleting_a_missing_event_is_not_a_failure() {
        assert!(already_gone(&http_error(StatusCode::NOT_FOUND)));
        assert!(already_gone(&http_error(StatusCode::GONE)));
    }

    #[test]
    fn test_other_delete_errors_are_failures() {
        assert!(!already_gone(&http_error(StatusCode::FORBIDDEN)));
        assert!(!already_gone(&anyhow!("transport error")));
    }

    // --- run_all ---

    #[tokio::test]
    async fn test_run_all_continues_past_a_failure() {
        let ran = AtomicUsize::new(0);
        let write = |result: Result<()>| {
            let ran = &ran;
            async move {
                ran.fetch_add(1, Ordering::Relaxed);
                result
            }
            .boxed()
        };

        let result = run_all(vec![
            ("create a".to_owned(), write(Err(anyhow!("boom")))),
            ("update b".to_owned(), write(Ok(()))),
            ("delete c".to_owned(), write(Err(anyhow!("bang")))),
            ("delete d".to_owned(), write(Ok(()))),
        ])
        .await;

        assert_eq!(ran.load(Ordering::Relaxed), 4);
        let message = result.unwrap_err().to_string();
        assert!(message.contains("create a"), "{message}");
        assert!(message.contains("delete c"), "{message}");
        assert!(!message.contains("update b"), "{message}");
    }

    #[tokio::test]
    async fn test_run_all_succeeds_when_every_write_does() {
        assert!(run_all(Vec::new()).await.is_ok());
        assert!(
            run_all(vec![("create a".to_owned(), async { Ok(()) }.boxed())])
                .await
                .is_ok()
        );
    }

    // --- next_date ---

    #[test]
    fn test_next_date_normal() {
        assert_eq!(next_date("2024-03-15").unwrap(), "2024-03-16");
    }

    #[test]
    fn test_next_date_month_boundary() {
        assert_eq!(next_date("2024-01-31").unwrap(), "2024-02-01");
    }

    #[test]
    fn test_next_date_year_boundary() {
        assert_eq!(next_date("2024-12-31").unwrap(), "2025-01-01");
    }

    #[test]
    fn test_next_date_leap_day() {
        assert_eq!(next_date("2024-02-29").unwrap(), "2024-03-01");
    }

    #[test]
    fn test_next_date_invalid_errors() {
        assert!(next_date("not-a-date").is_err());
    }

    // --- event_times ---

    #[test]
    fn test_event_times_both_present() {
        let (start, end) = event_times(
            Some("2024-01-15T10:00:00-05:00"),
            Some("2024-01-15T22:00:00-05:00"),
            day("2024-01-20"),
        )
        .unwrap();
        assert_eq!(
            start,
            json!({ "dateTime": "2024-01-15T10:00:00-05:00", "timeZone": "America/New_York" })
        );
        assert_eq!(
            end,
            json!({ "dateTime": "2024-01-15T22:00:00-05:00", "timeZone": "America/New_York" })
        );
    }

    #[test]
    fn test_event_times_start_only_uses_date_format() {
        let (start, end) =
            event_times(Some("2024-01-15T10:00:00-05:00"), None, day("2024-01-15")).unwrap();
        assert_eq!(start, json!({ "date": "2024-01-15" }));
        assert_eq!(end, json!({ "date": "2024-01-16" }));
    }

    #[test]
    fn test_event_times_start_only_month_boundary() {
        let (start, end) =
            event_times(Some("2024-03-31T08:00:00-04:00"), None, day("2024-03-31")).unwrap();
        assert_eq!(start, json!({ "date": "2024-03-31" }));
        assert_eq!(end, json!({ "date": "2024-04-01" }));
    }

    #[test]
    fn test_event_times_open_ended_alert_runs_through_today() {
        let (start, end) =
            event_times(Some("2024-01-15T10:00:00-05:00"), None, day("2024-01-20")).unwrap();
        assert_eq!(start, json!({ "date": "2024-01-15" }));
        assert_eq!(end, json!({ "date": "2024-01-21" }));
    }

    #[test]
    fn test_event_times_open_ended_alert_starting_later_covers_its_start() {
        let (start, end) =
            event_times(Some("2024-01-15T10:00:00-05:00"), None, day("2024-01-10")).unwrap();
        assert_eq!(start, json!({ "date": "2024-01-15" }));
        assert_eq!(end, json!({ "date": "2024-01-16" }));
    }

    #[test]
    fn test_event_times_neither_returns_today_tomorrow() {
        let (start, end) = event_times(None, None, day("2024-06-01")).unwrap();
        assert!(start.get("date").is_some(), "start should have 'date' key");
        assert!(end.get("date").is_some(), "end should have 'date' key");
        // end date is day after start date
        let start_date = start["date"].as_str().unwrap();
        let end_date = end["date"].as_str().unwrap();
        assert_eq!(next_date(start_date).unwrap(), end_date);
    }

    // --- event_body ---

    #[test]
    fn test_event_body_summary_delay_no_duration_uses_first_sentence() {
        let alert = make_alert(
            "Red",
            "DELAY",
            Some("2024-06-01T09:00:00-04:00"),
            Some("2024-06-01T23:00:00-04:00"),
        );
        let summary = event_summary(&alert, LinePrefixMode::Include);
        let body = event_body(&alert, &summary, None, day("2024-06-01")).unwrap();
        assert_eq!(body["summary"], "[Red Line] Test header");
    }

    #[test]
    fn test_event_body_summary_delay_about_minutes() {
        let mut alert = make_alert(
            "Red",
            "DELAY",
            Some("2026-02-23T05:49:00-05:00"),
            Some("2026-02-23T13:47:00-05:00"),
        );
        alert.attributes.header = "Red Line Braintree Branch: Delays of about 20 minutes due to a signal problem at Braintree.".to_owned();
        let summary = event_summary(&alert, LinePrefixMode::Include);
        let body = event_body(&alert, &summary, None, day("2024-06-01")).unwrap();
        assert_eq!(body["summary"], "[Red Line] Delay ~20 minutes");
    }

    #[test]
    fn test_event_body_summary_delay_up_to_minutes() {
        let mut alert = make_alert(
            "Blue",
            "DELAY",
            Some("2026-02-23T11:16:00-05:00"),
            Some("2026-02-23T13:47:00-05:00"),
        );
        alert.attributes.header = "Blue Line: Delays of up to 20 minutes due to signal problem near Wonderland. Trains may stand by at stations.".to_owned();
        let summary = event_summary(&alert, LinePrefixMode::Include);
        let body = event_body(&alert, &summary, None, day("2024-06-01")).unwrap();
        assert_eq!(body["summary"], "[Blue Line] Delay ~20 minutes");
    }

    #[test]
    fn test_event_body_summary_suspension_uses_first_sentence() {
        let alert = make_alert(
            "Green-B",
            "SUSPENSION",
            Some("2024-06-01T09:00:00-04:00"),
            None,
        );
        let summary = event_summary(&alert, LinePrefixMode::Include);
        let body = event_body(&alert, &summary, None, day("2024-06-01")).unwrap();
        assert_eq!(body["summary"], "[Green Line] Test header");
    }

    #[test]
    fn test_event_body_summary_service_change_no_location_uses_first_sentence() {
        let mut alert = make_alert(
            "MBTA",
            "SERVICE_CHANGE",
            Some("2026-02-23T03:00:00-05:00"),
            Some("2026-02-24T02:59:00-05:00"),
        );
        alert.attributes.header = "Due to severe weather, Subway, Bus, and Commuter Rail are operating on a reduced schedule. Ferry service is canceled.".to_owned();
        let summary = event_summary(&alert, LinePrefixMode::Include);
        let body = event_body(&alert, &summary, None, day("2024-06-01")).unwrap();
        assert_eq!(
            body["summary"],
            "[MBTA] Due to severe weather, Subway, Bus, and Commuter Rail are operating on a reduced schedule"
        );
    }

    #[test]
    fn test_event_body_summary_shuttle_with_location() {
        let mut alert = make_alert(
            "Red",
            "SHUTTLE",
            Some("2024-06-01T09:00:00-04:00"),
            Some("2024-06-01T23:00:00-04:00"),
        );
        alert.attributes.header = "Red Line: Shuttle buses will replace service between Broadway and Ashmont this weekend.".to_owned();
        let summary = event_summary(&alert, LinePrefixMode::Include);
        let body = event_body(&alert, &summary, None, day("2024-06-01")).unwrap();
        assert_eq!(
            body["summary"],
            "[Red Line] Shuttle between Broadway and Ashmont"
        );
    }

    #[test]
    fn test_event_body_summary_station_issue_uses_first_sentence() {
        let mut alert = make_alert(
            "Orange",
            "STATION_ISSUE",
            Some("2025-06-30T03:00:00-04:00"),
            None,
        );
        alert.attributes.header = "Jackson Square: The stairway connecting the Jackson Sq lobby and the south end of the platform is closed until winter 2026. Use the stairway at the north end of the platform.".to_owned();
        let summary = event_summary(&alert, LinePrefixMode::Include);
        let body = event_body(&alert, &summary, None, day("2024-06-01")).unwrap();
        assert_eq!(
            body["summary"],
            "[Orange Line] Jackson Square: The stairway connecting the Jackson Sq lobby and the south end of the platform is closed until winter 2026"
        );
    }

    #[test]
    fn test_event_body_summary_shuttle_with_due_cause() {
        let mut alert = make_alert(
            "Blue",
            "SHUTTLE",
            Some("2026-02-25T05:13:00-05:00"),
            Some("2026-02-25T08:27:00-05:00"),
        );
        alert.attributes.header = "Blue Line: Shuttle buses replacing service between Suffolk Downs and Maverick due to a power problem at Airport.".to_owned();
        let summary = event_summary(&alert, LinePrefixMode::Include);
        let body = event_body(&alert, &summary, None, day("2024-06-01")).unwrap();
        assert_eq!(
            body["summary"],
            "[Blue Line] Shuttle between Suffolk Downs and Maverick"
        );
    }

    #[test]
    fn test_event_body_summary_service_change_between() {
        let mut alert = make_alert(
            "Red",
            "SERVICE_CHANGE",
            Some("2024-06-01T09:00:00-04:00"),
            Some("2024-06-01T23:00:00-04:00"),
        );
        alert.attributes.header = "Red Line Ashmont Branch: Service between JFK/UMass and Ashmont will operate with two shuttle trains from April 10 - 30 to allow for critical track work.".to_owned();
        let summary = event_summary(&alert, LinePrefixMode::Include);
        let body = event_body(&alert, &summary, None, day("2024-06-01")).unwrap();
        assert_eq!(
            body["summary"],
            "[Red Line] Service change between JFK/UMass and Ashmont"
        );
    }

    // --- line_prefix_for_alert ---

    #[test]
    fn test_line_prefix_single_config_always_include() {
        let alert = make_alert("Red", "DELAY", None, None);
        let config = CalendarConfig::Single("cal".to_string());
        assert!(matches!(
            line_prefix_for_alert(&alert, "cal", &config),
            LinePrefixMode::Include
        ));
    }

    #[test]
    fn test_line_prefix_definitive_match_omits() {
        let alert = make_alert("Red", "DELAY", None, None);
        assert!(matches!(
            line_prefix_for_alert(&alert, "cal-red", &per_line_config()),
            LinePrefixMode::Omit
        ));
    }

    #[test]
    fn test_line_prefix_fallback_no_route_includes() {
        let alert = Alert::builder().id("x").header("Test").null_route().build();
        assert!(matches!(
            line_prefix_for_alert(&alert, "cal-default", &per_line_config()),
            LinePrefixMode::Include
        ));
    }

    #[test]
    fn test_line_prefix_known_line_not_in_map_includes() {
        // Line is identified as Red but Red has no calendar mapping
        let alert = make_alert("Red", "DELAY", None, None);
        let config = CalendarConfig::PerLine {
            map: [(Line::Orange, "cal-orange".to_owned())].into(),
            default: "cal-default".to_owned(),
        };
        assert!(matches!(
            line_prefix_for_alert(&alert, "cal-default", &config),
            LinePrefixMode::Include
        ));
    }

    #[test]
    fn test_line_prefix_red_alert_on_default_calendar_includes() {
        // Red is mapped to cal-red; a Red alert on the default calendar → Include
        let alert = make_alert("Red", "DELAY", None, None);
        assert!(matches!(
            line_prefix_for_alert(&alert, "cal-default", &per_line_config()),
            LinePrefixMode::Include
        ));
    }

    // --- SharedSummaries ---

    /// Titles a Red and Orange alert for the Red and default calendars at the
    /// same time, with a summarizer that yields before replying `reply`, as a
    /// network call would. Returns both titles and the number of calls made.
    async fn summarize_for_two_calendars(
        reply: Option<&str>,
    ) -> (AlertSummary, AlertSummary, usize) {
        let mut config = per_line_config();
        if let CalendarConfig::PerLine { map, .. } = &mut config {
            map.remove(&Line::Orange);
        }
        let alert = make_alert_multi_route(&["Red", "Orange"], "DELAY");
        let calls = AtomicUsize::new(0);
        let summaries = SharedSummaries::new(&[&alert], |_| {
            async {
                calls.fetch_add(1, Ordering::Relaxed);
                tokio::task::yield_now().await;
                reply.map(str::to_owned)
            }
            .boxed()
        });

        let title = |calendar_id| {
            summaries.get(&alert, line_prefix_for_alert(&alert, calendar_id, &config))
        };
        let (red, default) = futures::join!(title("cal-red"), title("cal-default"));

        (red, default, calls.load(Ordering::Relaxed))
    }

    #[tokio::test]
    async fn test_shared_summaries_call_once_for_an_alert_on_two_calendars() {
        let (red, default, calls) = summarize_for_two_calendars(Some("Signal Problem")).await;

        assert_eq!(calls, 1);
        assert_eq!(red.raw.as_deref(), Some("Signal Problem"));
        assert_eq!(default.raw.as_deref(), Some("Signal Problem"));
        assert_eq!(red.display, "Signal Problem");
        assert!(default.display.starts_with('['), "{}", default.display);
        assert!(
            default.display.ends_with("] Signal Problem"),
            "{}",
            default.display
        );
    }

    #[tokio::test]
    async fn test_shared_summaries_share_a_failed_call() {
        let (red, default, calls) = summarize_for_two_calendars(None).await;

        assert_eq!(calls, 1);
        assert!(red.raw.is_none());
        assert!(default.raw.is_none());
        assert_eq!(red.display, "Test header");
        assert!(
            default.display.ends_with("] Test header"),
            "{}",
            default.display
        );
    }

    #[tokio::test]
    async fn test_shared_summaries_call_only_for_requested_alerts() {
        let written = make_alert("Red", "DELAY", None, None);
        let unchanged = make_alert_no_period("Red", "DELAY");
        let called = std::sync::Mutex::new(Vec::new());
        let summaries = SharedSummaries::new(&[&written, &unchanged], |alert| {
            async {
                called.lock().unwrap().push(alert.id.clone());
                None
            }
            .boxed()
        });
        assert!(called.lock().unwrap().is_empty());

        summaries.get(&written, LinePrefixMode::Omit).await;

        assert_eq!(*called.lock().unwrap(), [written.id.as_str()]);
    }

    // --- event_description ---

    #[test]
    fn test_event_description_header_only() {
        let mut alert = make_alert("Red", "DELAY", None, None);
        alert.attributes.description = None;
        assert_eq!(event_description(&alert), "Test header");
    }

    #[test]
    fn test_event_description_header_and_description() {
        let alert = make_alert("Red", "DELAY", None, None);
        // make_alert sets description = Some("Test description")
        assert_eq!(event_description(&alert), "Test header\n\nTest description");
    }

    #[test]
    fn test_event_description_header_and_url() {
        let mut alert = make_alert("Red", "DELAY", None, None);
        alert.attributes.description = None;
        alert.attributes.url = Some("https://mbta.com/RedLine".to_owned());
        assert_eq!(
            event_description(&alert),
            "Test header\n\nhttps://mbta.com/RedLine"
        );
    }

    #[test]
    fn test_event_description_all_fields() {
        let mut alert = make_alert("Red", "SHUTTLE", None, None);
        alert.attributes.url = Some("https://mbta.com/RedLine".to_owned());
        assert_eq!(
            event_description(&alert),
            "Test header\n\nTest description\n\nhttps://mbta.com/RedLine"
        );
    }

    #[test]
    fn test_event_description_trims_whitespace() {
        let mut alert = make_alert("Red", "DELAY", None, None);
        alert.attributes.header = "  Header with spaces  ".to_owned();
        alert.attributes.description = Some("  Description with spaces  ".to_owned());
        assert_eq!(
            event_description(&alert),
            "Header with spaces\n\nDescription with spaces"
        );
    }

    #[test]
    fn test_event_body_description() {
        let alert = make_alert(
            "Orange",
            "DELAY",
            Some("2024-06-01T09:00:00-04:00"),
            Some("2024-06-01T23:00:00-04:00"),
        );
        let summary = event_summary(&alert, LinePrefixMode::Include);
        let body = event_body(&alert, &summary, None, day("2024-06-01")).unwrap();
        assert_eq!(body["description"], "Test header\n\nTest description");
    }

    #[test]
    fn test_event_body_datetimes_when_both_present() {
        let alert = make_alert(
            "Red",
            "DELAY",
            Some("2024-06-01T09:00:00-04:00"),
            Some("2024-06-01T23:00:00-04:00"),
        );
        let summary = event_summary(&alert, LinePrefixMode::Include);
        let body = event_body(&alert, &summary, None, day("2024-06-01")).unwrap();
        assert_eq!(
            body["start"],
            json!({ "dateTime": "2024-06-01T09:00:00-04:00", "timeZone": "America/New_York" })
        );
        assert_eq!(
            body["end"],
            json!({ "dateTime": "2024-06-01T23:00:00-04:00", "timeZone": "America/New_York" })
        );
    }

    #[test]
    fn test_event_body_dates_when_no_end() {
        let alert = make_alert("Red", "DELAY", Some("2024-06-01T09:00:00-04:00"), None);
        let summary = event_summary(&alert, LinePrefixMode::Include);
        let body = event_body(&alert, &summary, None, day("2024-06-01")).unwrap();
        assert_eq!(body["start"], json!({ "date": "2024-06-01" }));
        assert_eq!(body["end"], json!({ "date": "2024-06-02" }));
    }

    #[test]
    fn test_event_body_extended_properties_without_ai_summary() {
        let alert = make_alert(
            "Red",
            "DELAY",
            Some("2024-06-01T09:00:00-04:00"),
            Some("2024-06-01T23:00:00-04:00"),
        );
        let summary = event_summary(&alert, LinePrefixMode::Include);
        let body = event_body(&alert, &summary, None, day("2024-06-01")).unwrap();
        let private = &body["extendedProperties"]["private"];
        assert_eq!(private["mbta_alert_source"], "true");
        assert_eq!(private["mbta_alert_id"], "alert-42");
        assert!(private.get("mbta_ai_summary").is_none());
    }

    #[test]
    fn test_event_body_extended_properties_with_ai_summary() {
        let alert = make_alert(
            "Red",
            "DELAY",
            Some("2024-06-01T09:00:00-04:00"),
            Some("2024-06-01T23:00:00-04:00"),
        );
        let body = event_body(
            &alert,
            "AI-generated title",
            Some("AI-generated title"),
            day("2024-06-01"),
        )
        .unwrap();
        let private = &body["extendedProperties"]["private"];
        assert_eq!(private["mbta_alert_source"], "true");
        assert_eq!(private["mbta_alert_id"], "alert-42");
        assert_eq!(private["mbta_ai_summary"], "AI-generated title");
    }

    #[test]
    fn test_event_body_no_period_falls_back_to_today() {
        let alert = make_alert_no_period("Orange", "SUSPENSION");
        let summary = event_summary(&alert, LinePrefixMode::Include);
        let body = event_body(&alert, &summary, None, day("2024-06-01")).unwrap();
        assert!(body["start"].get("date").is_some());
        assert!(body["end"].get("date").is_some());
    }

    // --- normalize_calendar_id ---

    #[test]
    fn test_normalize_calendar_id_already_suffixed() {
        let id = "abc123@group.calendar.google.com".to_owned();
        assert_eq!(normalize_calendar_id(id.clone()), id);
    }

    #[test]
    fn test_normalize_calendar_id_bare_adds_suffix() {
        assert_eq!(
            normalize_calendar_id("abc123".to_owned()),
            "abc123@group.calendar.google.com"
        );
    }

    // --- parse_calendar_ids ---

    #[test]
    fn test_parse_calendar_ids_per_line() -> Result<()> {
        let config = parse_calendar_ids(r#"{"default": "cal-default", "Red": "cal-red"}"#)?;
        let CalendarConfig::PerLine { map, default } = config else {
            panic!("expected PerLine config");
        };
        assert_eq!(default, "cal-default@group.calendar.google.com");
        assert_eq!(
            map.get(&Line::Red).map(String::as_str),
            Some("cal-red@group.calendar.google.com")
        );
        Ok(())
    }

    #[test]
    fn test_parse_calendar_ids_missing_default_errors() {
        assert!(parse_calendar_ids(r#"{"Red": "cal-red"}"#).is_err());
    }

    #[test]
    fn test_parse_calendar_ids_unknown_line_errors() {
        assert!(parse_calendar_ids(r#"{"default": "cal-default", "Gren": "cal-green"}"#).is_err());
    }

    #[test]
    fn test_parse_calendar_ids_invalid_json_errors() {
        assert!(parse_calendar_ids("not json").is_err());
    }

    // --- calendar_ids_for_alert ---

    fn per_line_config() -> CalendarConfig {
        CalendarConfig::PerLine {
            map: [
                (Line::Red, "cal-red".to_owned()),
                (Line::Orange, "cal-orange".to_owned()),
                (Line::Blue, "cal-blue".to_owned()),
                (Line::Green, "cal-green".to_owned()),
            ]
            .into(),
            default: "cal-default".to_owned(),
        }
    }

    fn make_alert_multi_route(routes: &[&str], effect: &str) -> Alert {
        let mut builder = Alert::builder().id("alert-multi").effect(effect);
        for route in routes {
            builder = builder.route(route);
        }
        builder.build()
    }

    fn make_alert_no_route(effect: &str) -> Alert {
        Alert::builder()
            .id("alert-no-route")
            .effect(effect)
            .null_route()
            .build()
    }

    #[test]
    fn test_calendar_ids_single_config_always_returns_single() {
        let config = CalendarConfig::Single("cal-all".to_owned());
        let alert = make_alert("Red", "DELAY", None, None);
        assert_eq!(calendar_ids_for_alert(&alert, &config), vec!["cal-all"]);
    }

    #[test]
    fn test_calendar_ids_per_line_single_route() {
        let config = per_line_config();
        let alert = make_alert("Blue", "DELAY", None, None);
        assert_eq!(calendar_ids_for_alert(&alert, &config), vec!["cal-blue"]);
    }

    #[test]
    fn test_calendar_ids_per_line_green_branch_maps_to_green() {
        let config = per_line_config();
        let alert = make_alert("Green-D", "SHUTTLE", None, None);
        assert_eq!(calendar_ids_for_alert(&alert, &config), vec!["cal-green"]);
    }

    #[test]
    fn test_calendar_ids_per_line_multi_route_returns_both() {
        let config = per_line_config();
        let alert = make_alert_multi_route(&["Red", "Orange"], "DELAY");
        let mut ids = calendar_ids_for_alert(&alert, &config);
        ids.sort();
        assert_eq!(ids, vec!["cal-orange", "cal-red"]);
    }

    #[test]
    fn test_calendar_ids_per_line_no_route_returns_default() {
        let config = per_line_config();
        let alert = make_alert_no_route("DELAY");
        assert_eq!(calendar_ids_for_alert(&alert, &config), vec!["cal-default"]);
    }

    #[test]
    fn test_calendar_ids_per_line_unknown_route_returns_default() {
        let config = per_line_config();
        let alert = make_alert("CR-Fitchburg", "DELAY", None, None);
        assert_eq!(calendar_ids_for_alert(&alert, &config), vec!["cal-default"]);
    }

    #[test]
    fn test_calendar_ids_by_alert_resolves_each_alert_once() {
        // Routing is resolved per alert, not per (alert, calendar) pair — the
        // per-calendar form re-ran the route lookup and re-fired its warnings
        // once for every configured calendar.
        let config = per_line_config();
        let red = make_alert("Red", "DELAY", None, None);
        let mut multi = make_alert_multi_route(&["Blue", "Orange"], "SHUTTLE");
        multi.id = "alert-multi".to_owned();
        let mut routeless = make_alert_no_route("DELAY");
        routeless.id = "alert-routeless".to_owned();

        let by_alert = calendar_ids_by_alert(&[&red, &multi, &routeless], &config);

        assert_eq!(by_alert.len(), 3);
        assert_eq!(by_alert[red.id.as_str()], vec!["cal-red"]);
        assert_eq!(by_alert[routeless.id.as_str()], vec!["cal-default"]);

        let mut multi_ids = by_alert[multi.id.as_str()].clone();
        multi_ids.sort();
        assert_eq!(multi_ids, vec!["cal-blue", "cal-orange"]);
    }

    #[test]
    fn test_calendar_ids_per_line_unmapped_line_returns_default() {
        let config = CalendarConfig::PerLine {
            map: [(Line::Red, "cal-red".to_owned())].into(),
            default: "cal-default".to_owned(),
        };
        let alert = make_alert("Blue", "DELAY", None, None);
        assert_eq!(calendar_ids_for_alert(&alert, &config), vec!["cal-default"]);
    }

    #[test]
    fn test_calendar_ids_per_line_deduplicates_same_calendar() {
        let config = CalendarConfig::PerLine {
            map: [
                (Line::Red, "cal-shared".to_owned()),
                (Line::Orange, "cal-shared".to_owned()),
            ]
            .into(),
            default: "cal-default".to_owned(),
        };
        let alert = make_alert_multi_route(&["Red", "Orange"], "DELAY");
        assert_eq!(calendar_ids_for_alert(&alert, &config), vec!["cal-shared"]);
    }

    // --- CalendarEvent::alert_id ---

    #[test]
    fn test_calendar_event_alert_id_present() {
        let mut private = HashMap::new();
        private.insert("mbta_alert_id".to_owned(), "alert-123".to_owned());
        let event = CalendarEvent {
            id: "event-1".to_owned(),
            start: None,
            extended_properties: Some(ExtendedProperties {
                private: Some(private),
            }),
        };
        assert_eq!(event.alert_id(), Some("alert-123"));
    }

    #[test]
    fn test_calendar_event_alert_id_missing_key() {
        let private = HashMap::new();
        let event = CalendarEvent {
            id: "event-1".to_owned(),
            start: None,
            extended_properties: Some(ExtendedProperties {
                private: Some(private),
            }),
        };
        assert_eq!(event.alert_id(), None);
    }

    #[test]
    fn test_calendar_event_alert_id_no_extended_properties() {
        let event = CalendarEvent {
            id: "event-1".to_owned(),
            start: None,
            extended_properties: None,
        };
        assert_eq!(event.alert_id(), None);
    }

    #[test]
    fn test_calendar_event_alert_id_no_private() {
        let event = CalendarEvent {
            id: "event-1".to_owned(),
            start: None,
            extended_properties: Some(ExtendedProperties { private: None }),
        };
        assert_eq!(event.alert_id(), None);
    }

    // --- plan_calendar_sync ---

    fn make_existing(
        alert_id: &str,
        event_id: &str,
        ai_summary: Option<&str>,
        hash: Option<&str>,
    ) -> HashMap<String, ExistingEvent> {
        [(
            alert_id.to_owned(),
            ExistingEvent {
                event_id: event_id.to_owned(),
                ai_summary: ai_summary.map(str::to_owned),
                state_hash: hash.map(str::to_owned),
                all_day_start: None,
            },
        )]
        .into()
    }

    // --- withdrawn alerts ---

    fn plan_withdrawal(all_day_start: Option<NaiveDate>) -> Vec<String> {
        let mut existing = make_existing("alert-42", "event-1", None, Some("hash"));
        existing.get_mut("alert-42").unwrap().all_day_start = all_day_start;
        plan_calendar_sync(&existing, &[], AiSummaries::Disabled, day("2024-06-05")).to_delete
    }

    #[test]
    fn test_plan_keeps_a_withdrawn_open_ended_event_that_has_started() {
        assert!(plan_withdrawal(Some(day("2024-06-01"))).is_empty());
        assert!(plan_withdrawal(Some(day("2024-06-05"))).is_empty());
    }

    #[test]
    fn test_plan_deletes_a_withdrawn_open_ended_event_that_never_started() {
        assert_eq!(plan_withdrawal(Some(day("2024-06-06"))), vec!["event-1"]);
    }

    #[test]
    fn test_plan_deletes_a_withdrawn_timed_event() {
        assert_eq!(plan_withdrawal(None), vec!["event-1"]);
    }

    #[test]
    fn test_event_list_reads_all_day_and_timed_starts() {
        let list: EventList = serde_json::from_value(json!({ "items": [
            { "id": "a", "start": { "date": "2024-06-01" } },
            { "id": "b", "start": { "dateTime": "2024-06-01T09:00:00-04:00" } },
        ]}))
        .unwrap();
        let dates: Vec<_> = list
            .items
            .iter()
            .map(|event| event.start.as_ref().unwrap().date)
            .collect();
        assert_eq!(dates, vec![Some(day("2024-06-01")), None]);
    }

    // --- event_state_hash ---

    #[test]
    fn test_event_state_hash_is_stable_for_identical_alerts() {
        let a = make_alert("Red", "DELAY", None, None);
        let b = make_alert("Red", "DELAY", None, None);
        assert_eq!(event_state_hash(&a), event_state_hash(&b));
    }

    #[test]
    fn test_event_state_hash_changes_with_effect() {
        // The title renders the effect, so a DELAY -> SUSPENSION flip with an
        // unchanged header must still re-sync the event.
        let delay = make_alert("Red", "DELAY", None, None);
        let suspension = make_alert("Red", "SUSPENSION", None, None);
        assert_ne!(event_state_hash(&delay), event_state_hash(&suspension));
    }

    #[test]
    fn test_event_state_hash_changes_with_route() {
        // The title renders the line name, and the route decides which calendar
        // the alert belongs to.
        let red = make_alert("Red", "DELAY", None, None);
        let blue = make_alert("Blue", "DELAY", None, None);
        assert_ne!(event_state_hash(&red), event_state_hash(&blue));
    }

    #[test]
    fn test_event_state_hash_follows_route_order() {
        // line_name renders the *first* informed entity's route, so the order is
        // semantic: reordering the entities changes the rendered title, and the
        // hash has to see that or the event keeps a stale line name forever.
        let red_first = Alert::builder().route("Red").route("Blue").build();
        let blue_first = Alert::builder().route("Blue").route("Red").build();

        assert_ne!(crate::line_name(&red_first), crate::line_name(&blue_first));
        assert_ne!(
            event_state_hash(&red_first),
            event_state_hash(&blue_first),
            "a title-changing reorder must not hash the same"
        );
    }

    #[test]
    fn test_plan_skip_when_hash_and_summary_match() {
        let alert = make_alert("Red", "DELAY", None, None);
        let current_hash = event_state_hash(&alert);
        let existing = make_existing(
            &alert.id,
            "event-1",
            Some("AI summary"),
            Some(&current_hash),
        );

        let plan = plan_calendar_sync(
            &existing,
            &[&alert],
            AiSummaries::Enabled,
            day("2024-06-01"),
        );

        assert!(plan.to_create.is_empty(), "no creates expected");
        assert!(plan.to_update.is_empty(), "no updates expected");
        assert!(plan.to_delete.is_empty(), "no deletes expected");
    }

    #[test]
    fn test_plan_update_when_hash_changed() {
        let alert = make_alert("Red", "DELAY", None, None);
        let existing = make_existing(
            &alert.id,
            "event-1",
            Some("Old summary"),
            Some("stale-hash"),
        );

        let plan = plan_calendar_sync(
            &existing,
            &[&alert],
            AiSummaries::Enabled,
            day("2024-06-01"),
        );

        assert!(plan.to_create.is_empty());
        assert_eq!(plan.to_update.len(), 1);
        assert_eq!(plan.to_update[0].0, "event-1");
        assert!(plan.to_delete.is_empty());
    }

    #[test]
    fn test_plan_update_when_ai_summary_missing_and_ai_is_configured() {
        // A summarizer is available but the event has no AI summary yet, so it
        // needs one write to populate it.
        let alert = make_alert("Red", "DELAY", None, None);
        let current_hash = event_state_hash(&alert);
        let existing = make_existing(&alert.id, "event-1", None, Some(&current_hash));

        let plan = plan_calendar_sync(
            &existing,
            &[&alert],
            AiSummaries::Enabled,
            day("2024-06-01"),
        );

        assert!(plan.to_create.is_empty());
        assert_eq!(plan.to_update.len(), 1);
    }

    #[test]
    fn test_plan_skip_without_ai_when_hash_matches() {
        // With no summarizer configured, no run will ever produce an AI summary.
        // Demanding one rewrites every event on every sync, forever.
        let alert = make_alert("Red", "DELAY", None, None);
        let current_hash = event_state_hash(&alert);
        let existing = make_existing(&alert.id, "event-1", None, Some(&current_hash));

        let plan = plan_calendar_sync(
            &existing,
            &[&alert],
            AiSummaries::Disabled,
            day("2024-06-01"),
        );

        assert!(plan.to_create.is_empty());
        assert!(plan.to_update.is_empty(), "no rewrite expected");
        assert!(plan.to_delete.is_empty());
    }

    #[test]
    fn test_plan_update_without_ai_when_hash_differs() {
        let alert = make_alert("Red", "DELAY", None, None);
        let existing = make_existing(&alert.id, "event-1", None, Some("stale-hash"));

        let plan = plan_calendar_sync(
            &existing,
            &[&alert],
            AiSummaries::Disabled,
            day("2024-06-01"),
        );

        assert_eq!(plan.to_update.len(), 1);
    }

    #[test]
    fn test_event_body_always_writes_the_state_hash() {
        // Without the hash there is nothing for the next sync to compare against,
        // so every event lands in to_update on every run.
        let alert = make_alert("Red", "DELAY", None, None);

        let body = event_body(&alert, "Some summary", None, day("2024-06-01")).unwrap();
        let private = &body["extendedProperties"]["private"];

        assert_eq!(private["mbta_alert_state_hash"], event_state_hash(&alert));
        assert!(private.get("mbta_ai_summary").is_none());
    }

    #[test]
    fn test_plan_create_for_new_alert() {
        let alert = make_alert("Red", "DELAY", None, None);
        let existing = HashMap::new();

        let plan = plan_calendar_sync(
            &existing,
            &[&alert],
            AiSummaries::Enabled,
            day("2024-06-01"),
        );

        assert_eq!(plan.to_create.len(), 1);
        assert!(plan.to_update.is_empty());
        assert!(plan.to_delete.is_empty());
    }

    #[test]
    fn test_plan_delete_stale_event() {
        let existing = make_existing("stale-alert", "event-99", Some("summary"), Some("hash"));

        let plan = plan_calendar_sync(&existing, &[], AiSummaries::Enabled, day("2024-06-01"));

        assert!(plan.to_create.is_empty());
        assert!(plan.to_update.is_empty());
        assert_eq!(plan.to_delete.len(), 1);
        assert_eq!(plan.to_delete[0], "event-99");
    }

    #[test]
    fn test_plan_mixed_create_update_skip_delete() {
        let alert_skip = make_alert("Red", "DELAY", None, None);
        let mut alert_update = make_alert("Blue", "SUSPENSION", None, None);
        alert_update.id = "alert-update".to_owned();
        let mut alert_create = make_alert("Orange", "SHUTTLE", None, None);
        alert_create.id = "alert-create".to_owned();

        let skip_hash = event_state_hash(&alert_skip);
        let existing: HashMap<String, ExistingEvent> = [
            (
                alert_skip.id.clone(),
                ExistingEvent {
                    event_id: "event-skip".to_owned(),
                    ai_summary: Some("summary".to_owned()),
                    state_hash: Some(skip_hash),
                    all_day_start: None,
                },
            ),
            (
                alert_update.id.clone(),
                ExistingEvent {
                    event_id: "event-update".to_owned(),
                    ai_summary: Some("old".to_owned()),
                    state_hash: Some("stale".to_owned()),
                    all_day_start: None,
                },
            ),
            (
                "stale-alert".to_owned(),
                ExistingEvent {
                    event_id: "event-stale".to_owned(),
                    ai_summary: Some("x".to_owned()),
                    state_hash: Some("h".to_owned()),
                    all_day_start: None,
                },
            ),
        ]
        .into();

        let plan = plan_calendar_sync(
            &existing,
            &[&alert_skip, &alert_update, &alert_create],
            AiSummaries::Enabled,
            day("2024-06-01"),
        );

        assert_eq!(plan.to_create.len(), 1);
        assert_eq!(plan.to_create[0].id, "alert-create");
        assert_eq!(plan.to_update.len(), 1);
        assert_eq!(plan.to_update[0].0, "event-update");
        assert_eq!(plan.to_delete.len(), 1);
        assert_eq!(plan.to_delete[0], "event-stale");
    }
}
