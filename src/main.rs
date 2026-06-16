#![deny(unused_imports)]

use std::io;

use base64::Engine;
use chrono::Local;
use crossterm::{
    event::{Event, KeyCode, KeyEventKind},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use futures_util::{StreamExt};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap},
    Frame, Terminal,
};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::signal;
use tokio::sync::mpsc;
use tokio::time::sleep;
use uuid::Uuid;

// ==================== TYPES ====================

/// Deserialize an integer from a value that might be a number, string, or sequence.
/// Any unexpected type (including arrays) silently defaults to 0.
fn de_int_from_value<'de, D>(deserializer: D) -> Result<i32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = serde_json::Value::deserialize(deserializer)?;
    Ok(match v {
        serde_json::Value::Number(n) => n.as_i64().unwrap_or(0) as i32,
        serde_json::Value::String(s) => s.parse::<i32>().unwrap_or(0),
        _ => 0,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AllQuestsResponse {
    pub quests: Vec<Quest>,
    #[serde(default)]
    pub excluded_quests: Vec<serde_json::Value>,
    pub quest_enrollment_blocked_until: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Quest {
    pub id: String,
    pub config: QuestConfig,
    pub user_status: Option<QuestUserStatus>,
    #[serde(default, deserialize_with = "de_int_from_value")]
    pub targeted_content: i32,
    #[serde(default)]
    pub preview: bool,
    pub traffic_metadata_raw: Option<String>,
    pub traffic_metadata_sealed: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuestConfig {
    pub id: String,
    #[serde(default, deserialize_with = "de_int_from_value")]
    pub config_version: i32,
    pub starts_at: Option<String>,
    pub expires_at: Option<String>,
    #[serde(default, deserialize_with = "de_int_from_value")]
    pub features: i32,
    pub application: Option<QuestApplication>,
    #[serde(default)]
    pub assets: serde_json::Value,
    #[serde(default)]
    pub colors: serde_json::Value,
    pub messages: Option<QuestMessages>,
    pub rewards_config: Option<QuestRewardsConfig>,
    pub task_config_v2: Option<TaskConfigV2>,
    pub video_metadata: Option<serde_json::Value>,
    pub cosponsor_metadata: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuestRewardsConfig {
    #[serde(default, deserialize_with = "de_int_from_value")]
    pub assignment_method: i32,
    #[serde(default)]
    pub rewards: Vec<serde_json::Value>,
    pub rewards_expire_at: Option<String>,
    #[serde(default)]
    pub platforms: Vec<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuestApplication {
    pub id: Option<String>,
    pub name: Option<String>,
    pub link: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuestMessages {
    pub quest_name: Option<String>,
    pub game_title: Option<String>,
    pub game_publisher: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskConfigV2 {
    pub tasks: HashMap<String, TaskInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskInfo {
    #[serde(rename = "type")]
    pub task_type: Option<String>,
    pub target: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuestUserStatus {
    pub user_id: Option<String>,
    pub quest_id: Option<String>,
    pub enrolled_at: Option<String>,
    pub completed_at: Option<String>,
    pub claimed_at: Option<String>,
    pub progress: Option<HashMap<String, TaskProgress>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskProgress {
    pub event_name: Option<String>,
    pub value: Option<f64>,
    pub updated_at: Option<String>,
    pub completed_at: Option<String>,
}

// ==================== APP STATE ====================

#[derive(Clone, PartialEq, Debug)]
enum AppState {
    InputToken,
    FetchingQuests,
    Idle,
    Error(String),
}

#[derive(Clone, PartialEq, Debug)]
enum QuestStatus {
    Pending,
    InProgress { progress: String },
    Completed,
    Failed(String),
    Skipped(String),
}

#[derive(Clone, Debug)]
struct QuestItem {
    quest: Quest,
    status: QuestStatus,
    task_type: String,
    is_android: bool,
}

/// Events sent from background quest tasks to the main loop.
enum QuestEvent {
    Log(String),
    Progress(usize, String),
    Completed(usize),
    Failed(usize, String),
    Skipped(usize, String),
}

struct App {
    state: AppState,
    token: String,
    quests: Vec<QuestItem>,
    logs: Vec<String>,
    selected_quest: usize,
    cancel: Arc<AtomicBool>,
}

impl App {
    fn new() -> Self {
        Self {
            state: AppState::InputToken,
            token: String::new(),
            quests: Vec::new(),
            logs: Vec::new(),
            selected_quest: 0,
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    fn add_log(&mut self, msg: String) {
        let timestamp = Local::now().format("%H:%M:%S");
        self.logs.push(format!("[{}] {}", timestamp, msg));
        if self.logs.len() > 200 {
            self.logs.remove(0);
        }
    }
}

// ==================== DISCORD CLIENT ====================

struct DiscordClient {
    http: Client,
    token: String,
    build_number: i64,
    base_url: String,
}

impl DiscordClient {
    fn new(token: String) -> Self {
        Self {
            http: Client::builder()
                .danger_accept_invalid_certs(false)
                .timeout(Duration::from_secs(30))
                .build()
                .unwrap_or_default(),
            token,
            build_number: 3467308,
            base_url: "https://discord.com/api/v9".to_string(),
        }
    }

    fn user_agent(&self) -> String {
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) discord/1.0.9236 Chrome/138.0.7204.251 Electron/37.6.0 Safari/537.36".to_string()
    }

    fn super_properties(&self) -> String {
        let props = json!({
            "os": "Windows",
            "browser": "Discord Client",
            "release_channel": "stable",
            "client_version": "1.0.9236",
            "os_version": "10.0.19045",
            "os_arch": "x64",
            "app_arch": "x64",
            "system_locale": "en-US",
            "has_client_mods": false,
            "client_launch_id": Uuid::new_v4().to_string(),
            "browser_user_agent": self.user_agent(),
            "browser_version": "37.6.0",
            "os_sdk_version": "19045",
            "client_build_number": self.build_number,
            "native_build_number": 81687,
            "client_event_source": null,
            "launch_signature": Uuid::new_v4().to_string(),
            "client_heartbeat_session_id": Uuid::new_v4().to_string(),
            "client_app_state": "focused"
        });
        base64::engine::general_purpose::STANDARD.encode(props.to_string().as_bytes())
    }

    fn base_headers(&self) -> reqwest::header::HeaderMap {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("Authorization", self.token.parse().unwrap());
        headers.insert("accept-language", "en-US".parse().unwrap());
        headers.insert("x-discord-locale", "en-US".parse().unwrap());
        headers.insert(
            "x-super-properties",
            self.super_properties().parse().unwrap(),
        );
        headers.insert("origin", "https://discord.com".parse().unwrap());
        headers.insert(
            "referer",
            "https://discord.com/channels/@me".parse().unwrap(),
        );
        headers.insert("User-Agent", self.user_agent().parse().unwrap());
        headers.insert("pragma", "no-cache".parse().unwrap());
        headers.insert("priority", "u=1, i".parse().unwrap());
        headers.insert(
            "sec-ch-ua",
            r#""Not)A;Brand";v="8", "Chromium";v="138""#.parse().unwrap(),
        );
        headers.insert("sec-ch-ua-mobile", "?0".parse().unwrap());
        headers.insert("sec-ch-ua-platform", r#""Windows""#.parse().unwrap());
        headers.insert("sec-fetch-dest", "empty".parse().unwrap());
        headers.insert("sec-fetch-mode", "cors".parse().unwrap());
        headers.insert("sec-fetch-site", "same-origin".parse().unwrap());
        headers
    }

    async fn fetch_quests(&self) -> Result<AllQuestsResponse, String> {
        let url = format!("{}/quests/@me", self.base_url);
        let resp = self
            .http
            .get(&url)
            .headers(self.base_headers())
            .send()
            .await
            .map_err(|e| format!("HTTP request failed: {}", e))?;

        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| format!("Failed to read response: {}", e))?;

        if !status.is_success() {
            return Err(format!("HTTP {}: {} (body: {})", status.as_u16(), status.canonical_reason().unwrap_or(""), body));
        }

        match serde_json::from_str::<AllQuestsResponse>(&body) {
            Ok(r) => Ok(r),
            Err(e) => {
                let msg = format!("JSON parse error at column {}: {}", e.column(), e);
                let preview = if body.len() > 300 {
                    format!("{}...", &body[..300])
                } else {
                    body.clone()
                };
                Err(format!("{} | Body preview: {}", msg, preview))
            }
        }
    }

    async fn enroll_quest(&self, quest_id: &str, is_android: bool,
        traffic_raw: Option<&str>,
        traffic_sealed: Option<&str>,
    ) -> Result<(), String> {
        let location = if is_android { 12 } else { 11 };
        let url = format!("{}/quests/{}/enroll", self.base_url, quest_id);

        let mut headers = self.base_headers();
        headers.insert(
            "AndroidRequest",
            (if is_android { "true" } else { "false" }).parse().unwrap(),
        );

        let body = json!({
            "location": location,
            "is_targeted": false,
            "metadata_sealed": null,
            "traffic_metadata_raw": traffic_raw,
            "traffic_metadata_sealed": traffic_sealed,
        });

        let resp = self
            .http
            .post(&url)
            .headers(headers)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("Enroll request failed: {}", e))?;

        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("Enroll failed ({}): {}", status, text));
        }
        Ok(())
    }

    async fn send_video_progress(
        &self,
        quest_id: &str,
        timestamp: f64,
    ) -> Result<serde_json::Value, String> {
        let url = format!("{}/quests/{}/video-progress", self.base_url, quest_id);
        let body = json!({ "timestamp": timestamp });
        let resp = self
            .http
            .post(&url)
            .headers(self.base_headers())
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("Video progress request failed: {}", e))?;

        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("Video progress failed ({}): {}", status, text));
        }

        let text = resp.text().await.map_err(|e| format!("Read response failed: {}", e))?;
        serde_json::from_str(&text).map_err(|e| format!("Parse response failed: {}", e))
    }

    async fn send_heartbeat(
        &self,
        quest_id: &str,
        application_id: &str,
        terminal: bool,
    ) -> Result<serde_json::Value, String> {
        let url = format!("{}/quests/{}/heartbeat", self.base_url, quest_id);
        let body = json!({
            "application_id": application_id,
            "terminal": terminal
        });
        let resp = self
            .http
            .post(&url)
            .headers(self.base_headers())
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("Heartbeat request failed: {}", e))?;

        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("Heartbeat failed ({}): {}", status, text));
        }

        let text = resp.text().await.map_err(|e| format!("Read response failed: {}", e))?;
        serde_json::from_str(&text).map_err(|e| format!("Parse response failed: {}", e))
    }

    async fn send_activity_heartbeat(
        &self,
        quest_id: &str,
        stream_key: &str,
        terminal: bool,
    ) -> Result<serde_json::Value, String> {
        let url = format!("{}/quests/{}/heartbeat", self.base_url, quest_id);
        let body = json!({
            "stream_key": stream_key,
            "terminal": terminal
        });
        let resp = self
            .http
            .post(&url)
            .headers(self.base_headers())
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("Activity heartbeat request failed: {}", e))?;

        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("Activity heartbeat failed ({}): {}", status, text));
        }

        let text = resp.text().await.map_err(|e| format!("Read response failed: {}", e))?;
        serde_json::from_str(&text).map_err(|e| format!("Parse response failed: {}", e))
    }
}

// ==================== QUEST COMPLETION (background task) ====================

async fn run_quest_completion(
    client: DiscordClient,
    mut quest_item: QuestItem,
    index: usize,
    log_tx: mpsc::UnboundedSender<String>,
    event_tx: mpsc::UnboundedSender<QuestEvent>,
    cancel: Arc<AtomicBool>,
) {
    let send_log = |s: String| { let _ = log_tx.send(s.clone()); let _ = event_tx.send(QuestEvent::Log(s)); };
    let mut send_status = |status: QuestStatus, s: String| {
        quest_item.status = status;
        let _ = event_tx.send(match &quest_item.status {
            QuestStatus::Failed(_) => QuestEvent::Failed(index, s),
            QuestStatus::Skipped(_) => QuestEvent::Skipped(index, s),
            _ => return,
        });
    };

    let quest_name = quest_item.quest.config.messages.as_ref()
        .and_then(|m| m.quest_name.as_ref())
        .cloned()
        .unwrap_or_else(|| format!("Quest {}", &quest_item.quest.id));

    let task_config = quest_item.quest.config.task_config_v2.clone();
    let application_id = quest_item.quest.config.application.as_ref()
        .and_then(|a| a.id.clone())
        .unwrap_or_default();
    let application_name = quest_item.quest.config.application.as_ref()
        .and_then(|a| a.name.clone())
        .unwrap_or_else(|| "Unknown".to_string());

    let task_type = task_config.as_ref()
        .map(|tc| tc.tasks.keys().next().cloned().unwrap_or_default())
        .unwrap_or_default();
    let target = task_config.as_ref()
        .and_then(|tc| tc.tasks.values().next())
        .and_then(|t| t.target)
        .unwrap_or(0);

    quest_item.task_type = task_type.clone();

    if task_type.is_empty() {
        send_status(QuestStatus::Skipped("no task config".to_string()), format!("Quest \"{}\" skipped: no task config", quest_name));
        return;
    }

    let is_enrolled = quest_item.quest.user_status.as_ref()
        .and_then(|s| s.enrolled_at.as_ref())
        .is_some();

    if !is_enrolled {
        send_log(format!("Enrolling in quest \"{}\"...", quest_name));
        match client.enroll_quest(
            &quest_item.quest.id,
            quest_item.is_android,
            quest_item.quest.traffic_metadata_raw.as_deref(),
            quest_item.quest.traffic_metadata_sealed.as_deref(),
        ).await {
            Ok(()) => {
                send_log(format!("Enrolled in quest \"{}\"", quest_name));
            }
            Err(e) => {
                send_status(QuestStatus::Failed(format!("Enroll failed: {}", e)), format!("Enroll failed for \"{}\": {}", quest_name, e));
                return;
            }
        }
    } else {
        send_log(format!("Already enrolled in quest \"{}\"", quest_name));
    }

    if cancel.load(Ordering::Relaxed) { return; }

    match task_type.as_str() {
        "WATCH_VIDEO" | "WATCH_VIDEO_ON_MOBILE" => {
            send_log(format!("Spoofing video for \"{}\" ({}s needed)", quest_name, target));
            quest_item.status = QuestStatus::InProgress { progress: "0s".to_string() };
            let _ = event_tx.send(QuestEvent::Progress(index, "0s".to_string()));

            let enrolled_at_ms = quest_item.quest.user_status.as_ref()
                .and_then(|s| s.enrolled_at.as_ref())
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.timestamp_millis() as f64)
                .unwrap_or_else(|| chrono::Utc::now().timestamp_millis() as f64);

            let speed = 7.0;
            let interval = 7;

            let mut seconds_done: f64 = 0.0;
            while (seconds_done as i64) < target {
                if cancel.load(Ordering::Relaxed) { return; }

                let elapsed = (chrono::Utc::now().timestamp_millis() as f64 - enrolled_at_ms) / 1000.0;
                let max_allowed = elapsed + 10.0;
                let potential = seconds_done + speed;

                if potential <= max_allowed {
                    let send_ts = (target as f64).min(potential + rand::random::<f64>() * 0.5);
                    match client.send_video_progress(&quest_item.quest.id, send_ts).await {
                        Ok(val) => {
                            if val.get("completed_at").and_then(|v| v.as_str()).is_some() {
                                quest_item.status = QuestStatus::Completed;
    send_log(format!("Quest \"{}\" completed!", quest_name));
                                let _ = event_tx.send(QuestEvent::Completed(index));
                                return;
                            }
                        }
                        Err(e) => {
    send_log(format!("Video progress error: {}", e));
                        }
                    }
                    seconds_done = potential;
                    let pct = ((seconds_done / target as f64) * 100.0).min(100.0) as i32;
                    quest_item.status = QuestStatus::InProgress {
                        progress: format!("{}/{}s ({}%)", seconds_done as i32, target, pct),
                    };
                    let _ = event_tx.send(QuestEvent::Progress(index, format!("{}/{}s ({}%)", seconds_done as i32, target, pct)));
    send_log(format!("Progress: {}/{}s ({}%)", seconds_done as i32, target, pct));
                }

                if seconds_done >= target as f64 {
                    break;
                }
                sleep(Duration::from_secs(interval)).await;
            }

            let _ = client.send_video_progress(&quest_item.quest.id, target as f64).await;
            quest_item.status = QuestStatus::Completed;
    send_log(format!("Quest \"{}\" completed!", quest_name));
            let _ = event_tx.send(QuestEvent::Completed(index));
        }

        "PLAY_ON_DESKTOP" | "PLAY_ON_XBOX" | "PLAY_ON_PLAYSTATION" => {
    send_log(format!("Spoofing game for \"{}\" ({})", quest_name, application_name));
            quest_item.status = QuestStatus::InProgress { progress: "Starting...".to_string() };
            let _ = event_tx.send(QuestEvent::Progress(index, "Starting...".to_string()));

            loop {
                if cancel.load(Ordering::Relaxed) { return; }

                match client.send_heartbeat(&quest_item.quest.id, &application_id, false).await {
                    Ok(val) => {
                        if val.get("completed_at").and_then(|v| v.as_str()).is_some() {
                            break;
                        }
                        let done = val.pointer(&format!("/progress/{}/value", task_type))
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0);
                        let remaining = ((target as f64 - done) / 60.0).ceil() as i32;
                        quest_item.status = QuestStatus::InProgress {
                            progress: format!("{}/{}s ({}m left)", done as i32, target, remaining),
                        };
                        let _ = event_tx.send(QuestEvent::Progress(index, format!("{}/{}s ({}m left)", done as i32, target, remaining)));
    send_log(format!("Spoofing {} ({} min remaining)", application_name, remaining));
                    }
                    Err(e) => {
    send_log(format!("Heartbeat error: {}", e));
                    }
                }
                sleep(Duration::from_secs(20)).await;
            }

            let _ = client.send_heartbeat(&quest_item.quest.id, &application_id, true).await;
            quest_item.status = QuestStatus::Completed;
    send_log(format!("Quest \"{}\" completed!", quest_name));
            let _ = event_tx.send(QuestEvent::Completed(index));
        }

        "PLAY_ACTIVITY" => {
    send_log(format!("Spoofing activity for \"{}\" ({})", quest_name, application_name));
            quest_item.status = QuestStatus::InProgress { progress: "Starting...".to_string() };
            let _ = event_tx.send(QuestEvent::Progress(index, "Starting...".to_string()));
            let stream_key = "call:1:1";

            loop {
                if cancel.load(Ordering::Relaxed) { return; }

                match client.send_activity_heartbeat(&quest_item.quest.id, stream_key, false).await {
                    Ok(val) => {
                        if val.get("completed_at").and_then(|v| v.as_str()).is_some() {
                            break;
                        }
                        let done = val.pointer(&format!("/progress/{}/value", task_type))
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0);
                        let remaining = ((target as f64 - done) / 60.0).ceil() as i32;
                        quest_item.status = QuestStatus::InProgress {
                            progress: format!("{}/{}s ({}m left)", done as i32, target, remaining),
                        };
                        let _ = event_tx.send(QuestEvent::Progress(index, format!("{}/{}s ({}m left)", done as i32, target, remaining)));
    send_log(format!("Activity spoofing {} ({} min remaining)", application_name, remaining));
                    }
                    Err(e) => {
    send_log(format!("Activity heartbeat error: {}", e));
                    }
                }
                sleep(Duration::from_secs(20)).await;
            }

            let _ = client.send_activity_heartbeat(&quest_item.quest.id, stream_key, true).await;
            quest_item.status = QuestStatus::Completed;
    send_log(format!("Quest \"{}\" completed!", quest_name));
            let _ = event_tx.send(QuestEvent::Completed(index));
        }

        "STREAM_ON_DESKTOP" => {
            send_status(QuestStatus::Skipped("needs desktop app".to_string()), format!("Quest \"{}\" skipped (needs desktop app)", quest_name));
        }

        "ACHIEVEMENT_IN_ACTIVITY" => {
            send_status(QuestStatus::Skipped("needs browser".to_string()), format!("Quest \"{}\" skipped (needs browser)", quest_name));
        }

        other => {
            send_status(QuestStatus::Skipped(format!("Unknown type: {}", other)), format!("Quest \"{}\" skipped (unknown type: {})", quest_name, other));
        }
    }
}

// ==================== TUI ====================

fn ui(f: &mut Frame, app: &mut App) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),  // Token
            Constraint::Length(3),  // Status
            Constraint::Min(10),    // Quests + Details
            Constraint::Min(5),     // Logs
        ])
        .split(f.area());

    // Token
    let token_block = Block::default()
        .title(if app.state == AppState::InputToken {
            " Discord Token (Enter to submit, Esc to quit) "
        } else {
            " Discord Token (locked) "
        })
        .borders(Borders::ALL)
        .style(Style::default().fg(if app.state == AppState::InputToken {
            Color::Yellow
        } else {
            Color::Gray
        }));
    let token_display = if app.state == AppState::InputToken {
        format!("{}█", app.token)
    } else {
        let m = "*".repeat(app.token.len().min(20));
        format!("{}...", m)
    };
    f.render_widget(Paragraph::new(token_display).block(token_block), chunks[0]);

    // Status
    let status_text = match &app.state {
        AppState::InputToken => "Enter your Discord token".to_string(),
        AppState::FetchingQuests => "Fetching quests...".to_string(),
        AppState::Idle => {
            let total = app.quests.len();
            let done = app.quests.iter().filter(|q| matches!(q.status, QuestStatus::Completed)).count();
            let failed = app.quests.iter().filter(|q| matches!(q.status, QuestStatus::Failed(_))).count();
            let skipped = app.quests.iter().filter(|q| matches!(q.status, QuestStatus::Skipped(_))).count();
            if done + failed + skipped == total && total > 0 {
                format!("Done! {}/{}/{} completed/failed/skipped", done, failed, skipped)
            } else {
                format!("{} quests — select with ↑↓, press Enter to start, q to quit", total)
            }
        }
        AppState::Error(e) => format!("Error: {}", e),
    };
    let status_block = Block::default().title(" Status ").borders(Borders::ALL)
        .style(Style::default().fg(Color::Cyan));
    f.render_widget(Paragraph::new(status_text).block(status_block), chunks[1]);

    // Split middle row into quest list (left) and details (right)
    let mid = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(chunks[2]);

    // Quest list
    let items: Vec<ListItem> = app.quests.iter().enumerate().map(|(i, q)| {
        let icon = match &q.status {
            QuestStatus::Pending => "⏳",
            QuestStatus::InProgress { .. } => "🔄",
            QuestStatus::Completed => "✅",
            QuestStatus::Failed(_) => "❌",
            QuestStatus::Skipped(_) => "⏭️",
        };
        let name = q.quest.config.messages.as_ref()
            .and_then(|m| m.quest_name.as_ref())
            .map(|s| s.as_str())
            .unwrap_or(&q.quest.id);
        let sty = if i == app.selected_quest {
            Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        ListItem::new(Line::from(vec![
            Span::styled(format!(" {} ", icon), Style::default().fg(Color::White)),
            Span::styled(name.to_string(), sty),
        ]))
    }).collect();
    let mut lst = ListState::default();
    lst.select(Some(app.selected_quest));
    f.render_stateful_widget(
        List::new(items)
            .block(Block::default().title(format!(" Quests ({}) ", app.quests.len())).borders(Borders::ALL))
            .highlight_style(Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)),
        mid[0], &mut lst,
    );

    // Details
    let details = if let Some(q) = app.quests.get(app.selected_quest) {
        let name = q.quest.config.messages.as_ref()
            .and_then(|m| m.quest_name.as_ref()).map(|s| s.as_str()).unwrap_or("?");
        let game = q.quest.config.application.as_ref()
            .and_then(|a| a.name.as_ref()).map(|s| s.as_str()).unwrap_or("?");
        let pub_ = q.quest.config.messages.as_ref()
            .and_then(|m| m.game_publisher.as_ref()).map(|s| s.as_str()).unwrap_or("?");
        let tsk = q.quest.config.task_config_v2.as_ref()
            .and_then(|t| t.tasks.keys().next()).map(|s| s.as_str()).unwrap_or("?");
        let exp = q.quest.config.expires_at.as_ref().map(|s| s.as_str()).unwrap_or("?");

        let mut lines = vec![
            Line::from(vec![Span::styled("Name: ", Style::default().fg(Color::Gray)), Span::raw(name)]),
            Line::from(vec![Span::styled("Game: ", Style::default().fg(Color::Gray)), Span::raw(game)]),
            Line::from(vec![Span::styled("Publisher: ", Style::default().fg(Color::Gray)), Span::raw(pub_)]),
            Line::from(vec![Span::styled("Task: ", Style::default().fg(Color::Gray)), Span::raw(tsk)]),
            Line::from(vec![Span::styled("Expires: ", Style::default().fg(Color::Gray)), Span::raw(exp)]),
            Line::from(""),
        ];
        match &q.status {
            QuestStatus::Pending => lines.push(Line::from(Span::styled("Status: Pending", Style::default().fg(Color::Yellow)))),
            QuestStatus::InProgress { progress } => lines.push(Line::from(Span::styled(format!("Status: In Progress - {}", progress), Style::default().fg(Color::Cyan)))),
            QuestStatus::Completed => lines.push(Line::from(Span::styled("Status: Completed", Style::default().fg(Color::Green)))),
            QuestStatus::Failed(e) => lines.push(Line::from(Span::styled(format!("Status: Failed - {}", e), Style::default().fg(Color::Red)))),
            QuestStatus::Skipped(e) => lines.push(Line::from(Span::styled(format!("Status: Skipped - {}", e), Style::default().fg(Color::DarkGray)))),
        }
        lines
    } else {
        vec![Line::from("No quest selected")]
    };
    f.render_widget(
        Paragraph::new(details)
            .block(Block::default().title(" Quest Details ").borders(Borders::ALL))
            .wrap(Wrap { trim: true }),
        mid[1],
    );

    // Logs
    let vh = (chunks[3].height.saturating_sub(2)) as usize;
    let total = app.logs.len();
    let skip = if total > vh { total - vh } else { 0 };
    let log_lines: Vec<Line> = app.logs.iter().skip(skip).map(|l| Line::from(Span::raw(l.as_str()))).collect();
    f.render_widget(
        Paragraph::new(log_lines)
            .block(Block::default().title(format!(" Logs ({}) ", app.logs.len())).borders(Borders::ALL)),
        chunks[3],
    );
}

// ==================== MAIN ====================

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let mut app = App::new();
    let mut event_stream = crossterm::event::EventStream::new();
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<QuestEvent>();
    let ctrl_c = signal::ctrl_c();
    tokio::pin!(ctrl_c);

    let result = loop {
        terminal.draw(|f| ui(f, &mut app))?;

        tokio::select! {
            event = event_stream.next() => {
                if let Some(Ok(Event::Key(key))) = event {
                    if key.kind == KeyEventKind::Press {
                        match app.state {
                            AppState::InputToken => match key.code {
                                KeyCode::Esc => break Ok(()),
                                KeyCode::Enter => {
                                    let trimmed = app.token.trim().to_string();
                                    if !trimmed.is_empty() {
                                        app.token = trimmed;
                                        app.state = AppState::FetchingQuests;
                                        app.add_log("Fetching quests...".to_string());
                                    }
                                }
                                KeyCode::Char(c) => app.token.push(c),
                                KeyCode::Backspace => { app.token.pop(); }
                                _ => {}
                            },
                            _ => match key.code {
                                KeyCode::Esc | KeyCode::Char('q') => {
                                    app.cancel.store(true, Ordering::Relaxed);
                                    break Ok(());
                                }
                                KeyCode::Up | KeyCode::Char('k') => {
                                    if app.selected_quest > 0 { app.selected_quest -= 1; }
                                }
                                KeyCode::Down | KeyCode::Char('j') => {
                                    if app.selected_quest + 1 < app.quests.len() { app.selected_quest += 1; }
                                }
                                KeyCode::Enter => {
                                    if app.state == AppState::Idle {
                                        let idx = app.selected_quest;
                                        let pending = app.quests.get(idx).map(|q| matches!(q.status, QuestStatus::Pending)).unwrap_or(false);
                                        if pending {
                                            app.quests[idx].status = QuestStatus::InProgress { progress: "Queued".to_string() };
                                            let quest_item = app.quests[idx].clone();
                                            let token = app.token.clone();
                                            let cancel = app.cancel.clone();
                                            let tx2 = tx.clone();
                                            let et2 = event_tx.clone();

                                            app.add_log(format!("Queueing quest {}...", idx));

                                            tokio::spawn(async move {
                                                let client = DiscordClient::new(token);
                                                run_quest_completion(client, quest_item, idx, tx2, et2, cancel).await;
                                            });
                                        }
                                    }
                                }
                                _ => {}
                            },
                        }
                    }
                }
            }
            event = event_rx.recv() => {
                if let Some(ev) = event {
                    match ev {
                        QuestEvent::Log(msg) => { app.add_log(msg); }
                        QuestEvent::Progress(idx, progress) => {
                            if let Some(q) = app.quests.get_mut(idx) {
                                q.status = QuestStatus::InProgress { progress };
                            }
                        }
                        QuestEvent::Completed(idx) => {
                            if let Some(q) = app.quests.get_mut(idx) {
                                q.status = QuestStatus::Completed;
                            }
                        }
                        QuestEvent::Failed(idx, e) => {
                            if let Some(q) = app.quests.get_mut(idx) {
                                q.status = QuestStatus::Failed(e);
                            }
                        }
                        QuestEvent::Skipped(idx, e) => {
                            if let Some(q) = app.quests.get_mut(idx) {
                                q.status = QuestStatus::Skipped(e);
                            }
                        }
                    }
                }
            }
            msg = rx.recv() => {
                if let Some(msg) = msg { app.add_log(msg); }
            }
            _ = &mut ctrl_c => {
                app.cancel.store(true, Ordering::Relaxed);
                app.add_log("Ctrl+C pressed, exiting...".to_string());
                break Ok(());
            }
        }

        // State transitions
        match app.state.clone() {
            AppState::FetchingQuests => {
                app.add_log("Connecting to Discord API...".to_string());
                let client = DiscordClient::new(app.token.clone());

                match client.fetch_quests().await {
                    Ok(response) => {
                        if let Some(blocked) = &response.quest_enrollment_blocked_until {
                            app.state = AppState::Error(format!("Quest enrollment blocked until {}", blocked));
                            continue;
                        }

                        let count = response.quests.len();
                        app.add_log(format!("Found {} quest(s)", count));

                        for quest in response.quests {
                            let is_android = quest.config.task_config_v2.as_ref()
                                .map(|t| {
                                    t.tasks.contains_key("WATCH_VIDEO_ON_MOBILE")
                                    && !t.tasks.contains_key("WATCH_VIDEO")
                                })
                                .unwrap_or(false);

                            let is_completed = quest.user_status.as_ref()
                                .and_then(|s| s.completed_at.as_ref()).is_some();

                            let is_expired = quest.config.expires_at.as_ref()
                                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                                .map(|dt| chrono::Utc::now() > dt)
                                .unwrap_or(false);

                            let status = if is_completed { QuestStatus::Completed }
                                else if is_expired { QuestStatus::Skipped("Expired".to_string()) }
                                else { QuestStatus::Pending };

                            app.quests.push(QuestItem { quest, status, task_type: String::new(), is_android });
                        }

                        let valid = app.quests.iter().filter(|q| matches!(q.status, QuestStatus::Pending)).count();
                        app.add_log(format!("{} quest(s) ready to complete", valid));
                        app.state = AppState::Idle;
                    }
                    Err(e) => {
                        app.state = AppState::Error(format!("{}", e));
                    }
                }
            }
            _ => {}
        }
    };

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    result
}
