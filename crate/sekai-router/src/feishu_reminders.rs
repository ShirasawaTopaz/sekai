//! Persistent one-off reminders for a single Feishu Router.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::feishu_task_policy::atomic_replace;
use crate::json::Json;

const MAX_FILE: u64 = 2 * 1024 * 1024;
const MAX_ENTRIES: usize = 256;
const MAX_PERSONAL_PENDING: usize = 12;
const MAX_NOTE_BYTES: usize = 512;
const LIST_NOTE_CHARS: usize = 60;
const MAX_RESCHEDULE_MESSAGES: usize = 16;
const DAY: u64 = 86_400;
const SHANGHAI: u64 = 8 * 3600;
const LAST_SECOND: u64 = 4_133_951_999; // 2100-12-31 23:59:59 in Beijing
pub(crate) const USAGE: &str = "私聊提醒\n发送「10 分钟后提醒我准备评审」或 /remind 10m 准备评审\n/remind 2026-12-01 13:50 准备评审\n/remind list 查看提醒\n/remind move 1 2026-12-01 14:00 修改时间\n/remind cancel 1 取消提醒\n日期和时间使用北京时间。";

pub(crate) fn natural_command(text: &str) -> Option<String> {
    let (minutes, note) = text.split_once("分钟后提醒我")?;
    let minutes = minutes.trim();
    if minutes.is_empty() || !minutes.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let note = note.trim_start_matches(|character: char| {
        character.is_whitespace() || matches!(character, '，' | '：' | ',' | ':')
    });
    Some(format!("/remind {minutes}m {note}"))
}

#[derive(Clone)]
pub(crate) struct Reminder {
    pub(crate) id: u64,
    pub(crate) chat: String,
    pub(crate) senders: Vec<String>,
    message: String,
    reschedule_messages: Vec<String>,
    at: u64,
    note: String,
    state: &'static str,
}

impl Reminder {
    fn belongs_to(&self, chat: &str, sender: &str) -> bool {
        self.chat == chat && self.senders.first().is_some_and(|owner| owner == sender)
    }

    fn line(&self) -> String {
        format!("#{} · {} · {}", self.id, format_time(self.at), self.note)
    }

    pub(crate) fn notification(&self) -> String {
        format!("日程提醒\n{}", self.line())
    }
}

pub(crate) struct Reminders {
    path: PathBuf,
    app_id: String,
    entries: Vec<Reminder>,
}

impl Reminders {
    pub(crate) fn open(path: &Path, app_id: &str) -> io::Result<Self> {
        let mut store = Self {
            path: path.to_path_buf(),
            app_id: app_id.to_owned(),
            entries: Vec::new(),
        };
        let mut raw = String::new();
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_file() => {
                File::open(path)?
                    .take(MAX_FILE + 1)
                    .read_to_string(&mut raw)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if !path.parent().is_some_and(Path::is_dir) {
                    return Err(error);
                }
                return Ok(store);
            }
            Err(error) => return Err(error),
            _ => return Err(invalid_file()),
        }
        if raw.len() as u64 > MAX_FILE {
            return Err(invalid_file());
        }
        let root = Json::parse(&raw).map_err(|_| invalid_file())?;
        if root.get("version").and_then(Json::as_u64) != Some(1)
            || root.get("app_id").and_then(Json::as_str) != Some(app_id)
        {
            return Err(invalid_file());
        }
        let entries = root
            .get("reminders")
            .and_then(Json::as_array)
            .ok_or_else(invalid_file)?;
        if entries.len() > MAX_ENTRIES {
            return Err(invalid_file());
        }
        for item in entries {
            let reminder = decode(item).ok_or_else(invalid_file)?;
            if store
                .entries
                .last()
                .is_some_and(|entry| entry.id >= reminder.id)
            {
                return Err(invalid_file());
            }
            store.entries.push(reminder);
        }
        Ok(store)
    }

    pub(crate) fn command(
        &mut self,
        chat: &str,
        senders: &[String],
        message: &str,
        text: &str,
        now: u64,
    ) -> Result<String, &'static str> {
        let sender = senders.first().ok_or("无法识别提醒所属用户")?;
        if !valid_id(chat)
            || !valid_id(message)
            || senders.len() > 3
            || !senders.iter().all(|id| valid_id(id))
        {
            return Err("无法识别此会话或用户");
        }
        let args = text.strip_prefix("/remind").unwrap_or("").trim();
        if args.is_empty() || args == "help" {
            return Ok(USAGE.into());
        }
        if args == "list" {
            let mut active: Vec<_> = self
                .entries
                .iter()
                .filter(|r| r.belongs_to(chat, sender) && r.state == "pending")
                .collect();
            active.sort_unstable_by_key(|r| (r.at, r.id));
            let has_active = !active.is_empty();
            let mut text = if has_active {
                "待发送提醒（北京时间）"
            } else {
                "当前没有待发送提醒"
            }
            .to_string();
            for reminder in active {
                let preview: String = reminder.note.chars().take(LIST_NOTE_CHARS).collect();
                let suffix = if preview.len() < reminder.note.len() {
                    "…"
                } else {
                    ""
                };
                let _ = write!(
                    text,
                    "\n#{} · {} · {preview}{suffix}",
                    reminder.id,
                    format_time(reminder.at)
                );
            }
            for reminder in self
                .entries
                .iter()
                .rev()
                .filter(|r| {
                    r.belongs_to(chat, sender)
                        && matches!(r.state, "attempted" | "failed" | "denied")
                })
                .take(3)
            {
                let label = if reminder.state == "denied" {
                    "已停用（当前未授权）"
                } else {
                    "送达未确认"
                };
                let _ = write!(
                    text,
                    "\n#{} · {label} · {}",
                    reminder.id,
                    format_time(reminder.at)
                );
            }
            if has_active {
                text.push_str(
                    "\n\n改期用 /remind move 编号 日期 时间，取消用 /remind cancel 编号。",
                );
            }
            return Ok(text);
        }
        if let Some(rest) = after_command(args, "cancel") {
            let id: u64 = rest
                .trim()
                .parse()
                .map_err(|_| "用法：/remind cancel 编号")?;
            let reminder = self
                .entries
                .iter()
                .find(|r| r.id == id && r.belongs_to(chat, sender))
                .ok_or("找不到这条提醒")?;
            if reminder.state == "cancelled" {
                return Ok(format!("提醒 #{id} 已取消"));
            }
            if reminder.state != "pending" {
                return Err("提醒已进入发送流程，无法取消");
            }
            self.set_state(id, "cancelled")
                .map_err(|_| "无法保存取消操作，请稍后重试")?;
            return Ok(format!("提醒 #{id} 已取消"));
        }
        if let Some(previous) = self.entries.iter().find(|r| {
            r.belongs_to(chat, sender)
                && (r.message == message || r.reschedule_messages.iter().any(|id| id == message))
        }) {
            return Ok(format!("这条指令已处理 · #{}", previous.id));
        }
        if let Some(rest) = after_command(args, "move") {
            return self.reschedule(chat, sender, message, rest, now);
        }
        let (at, note) = parse_time(args, now)
            .ok_or("请填写未来的北京时间和提醒内容，例如 /remind 10m 准备评审")?;
        if self
            .entries
            .iter()
            .filter(|r| r.belongs_to(chat, sender) && r.state == "pending")
            .count()
            >= MAX_PERSONAL_PENDING
        {
            return Err("待发送提醒已达上限，请先取消一条");
        }
        let id = self.entries.last().map_or(1, |r| r.id + 1);
        if id >= i64::MAX as u64 {
            return Err("无法分配提醒编号");
        }
        let mut entries = self.entries.clone();
        if entries.len() == MAX_ENTRIES {
            let finished = entries
                .iter()
                .position(|r| r.state != "pending")
                .ok_or("提醒容量已满")?;
            entries.remove(finished);
        }
        let reminder = Reminder {
            id,
            chat: chat.into(),
            senders: senders.to_vec(),
            message: message.into(),
            reschedule_messages: Vec::new(),
            at,
            note: note.into(),
            state: "pending",
        };
        let response = format!("已设置私聊提醒（北京时间）\n{}", reminder.line());
        entries.push(reminder);
        self.commit(entries)
            .map_err(|_| "无法保存提醒，请检查 Router 配置")?;
        Ok(response)
    }

    fn reschedule(
        &mut self,
        chat: &str,
        sender: &str,
        message: &str,
        args: &str,
        now: u64,
    ) -> Result<String, &'static str> {
        const USAGE: &str = "用法：/remind move 编号 日期 时间，或 /remind move 编号 10m";
        let (id, time) = args.split_once(char::is_whitespace).ok_or(USAGE)?;
        let id: u64 = id.parse().map_err(|_| USAGE)?;
        let (at, extra) = parse_time_prefix(time.trim(), now).ok_or(USAGE)?;
        if !extra.is_empty() {
            return Err(USAGE);
        }
        let mut entries = self.entries.clone();
        let reminder = entries
            .iter_mut()
            .find(|r| r.id == id && r.belongs_to(chat, sender))
            .ok_or("找不到这条提醒")?;
        if reminder.state != "pending" {
            return Err("这条提醒已结束。请重新设置提醒。");
        }
        reminder.at = at;
        if reminder.reschedule_messages.len() >= MAX_RESCHEDULE_MESSAGES {
            reminder.reschedule_messages.remove(0);
        }
        reminder.reschedule_messages.push(message.into());
        let response = format!("已修改私聊提醒时间（北京时间）\n{}", reminder.line());
        self.commit(entries)
            .map_err(|_| "无法保存提醒，稍后可重试改期")?;
        Ok(response)
    }

    pub(crate) fn due(&self, now: u64) -> Option<Reminder> {
        self.entries
            .iter()
            .filter(|r| r.state == "pending" && r.at <= now)
            .min_by_key(|r| (r.at, r.id))
            .cloned()
    }

    pub(crate) fn set_state(&mut self, id: u64, state: &'static str) -> io::Result<()> {
        let mut entries = self.entries.clone();
        let reminder = entries
            .iter_mut()
            .find(|r| r.id == id)
            .ok_or_else(invalid_file)?;
        reminder.state = state;
        self.commit(entries)
    }

    fn commit(&mut self, entries: Vec<Reminder>) -> io::Result<()> {
        let items = entries.iter().map(|r| crate::json!({
            "id": r.id as i64,
            "chat": r.chat.as_str(),
            "senders": Json::array(r.senders.iter().map(|id| Json::string(id.as_str())).collect()),
            "reschedule_messages": Json::array(r.reschedule_messages.iter().map(|id| Json::string(id.as_str())).collect()),
            "message": r.message.as_str(), "at": r.at as i64, "note": r.note.as_str(), "state": r.state
        })).collect();
        let root = crate::json!({"version": 1, "app_id": self.app_id.as_str(), "reminders": Json::array(items)});
        atomic_replace(&self.path, root.to_compact_string().as_bytes())?;
        self.entries = entries;
        Ok(())
    }
}

fn invalid_file() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "提醒状态文件无效，或属于其他飞书应用",
    )
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && !id.chars().any(char::is_control)
}

fn decode(item: &Json) -> Option<Reminder> {
    let id = item
        .get("id")?
        .as_u64()
        .filter(|&id| id > 0 && id < i64::MAX as u64)?;
    let at = item.get("at")?.as_u64().filter(|&at| at <= LAST_SECOND)?;
    let chat = item.get("chat")?.as_str().filter(|id| valid_id(id))?.into();
    let message = item
        .get("message")?
        .as_str()
        .filter(|id| valid_id(id))?
        .into();
    let note = item
        .get("note")?
        .as_str()
        .filter(|note| !note.is_empty() && note.len() <= MAX_NOTE_BYTES)?
        .into();
    let ids = item.get("senders")?.as_array()?;
    if !(1..=3).contains(&ids.len()) {
        return None;
    }
    let senders = ids
        .iter()
        .map(|id| id.as_str().filter(|id| valid_id(id)).map(str::to_owned))
        .collect::<Option<Vec<_>>>()?;
    let reschedule_messages = match item.get("reschedule_messages") {
        Some(messages) => {
            let messages = messages.as_array()?;
            if messages.len() > MAX_RESCHEDULE_MESSAGES {
                return None;
            }
            messages
                .iter()
                .map(|id| id.as_str().filter(|id| valid_id(id)).map(str::to_owned))
                .collect::<Option<Vec<_>>>()?
        }
        None => Vec::new(),
    };
    let state = match item.get("state")?.as_str()? {
        "pending" => "pending",
        "cancelled" => "cancelled",
        "attempted" => "attempted",
        "sent" => "sent",
        "failed" => "failed",
        "denied" => "denied",
        _ => return None,
    };
    Some(Reminder {
        id,
        chat,
        senders,
        message,
        reschedule_messages,
        at,
        note,
        state,
    })
}

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn after_command<'a>(args: &'a str, command: &str) -> Option<&'a str> {
    let rest = args.strip_prefix(command)?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| rest.trim_start())
}

fn parse_time(args: &str, now: u64) -> Option<(u64, &str)> {
    let (at, note) = parse_time_prefix(args, now)?;
    (!note.is_empty() && note.len() <= MAX_NOTE_BYTES).then_some((at, note))
}

fn parse_time_prefix(args: &str, now: u64) -> Option<(u64, &str)> {
    let (first, rest) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
    let rest = rest.trim_start();
    let (at, note) = if let Some(minutes) = first.strip_suffix('m') {
        let minutes: u64 = minutes.parse().ok()?;
        (now.checked_add(minutes.checked_mul(60)?)?, rest)
    } else {
        let (clock, note) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        (parse_date(first, clock)?, note.trim_start())
    };
    (at > now && at <= LAST_SECOND).then_some((at, note))
}

fn leap(year: u64) -> bool {
    year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
}

fn month_days(year: u64) -> [u64; 12] {
    [
        31,
        28 + u64::from(leap(year)),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ]
}

fn parse_date(date: &str, clock: &str) -> Option<u64> {
    fn number(text: &str, width: usize) -> Option<u64> {
        (text.len() == width && text.bytes().all(|b| b.is_ascii_digit()))
            .then(|| text.parse().ok())
            .flatten()
    }
    let (year, month_day) = date.split_once('-')?;
    let (month, day) = month_day.split_once('-')?;
    let (hour, minute) = clock.split_once(':')?;
    let (year, month, day) = (number(year, 4)?, number(month, 2)?, number(day, 2)?);
    let (hour, minute) = (number(hour, 2)?, number(minute, 2)?);
    if !(1970..=2100).contains(&year) || !(1..=12).contains(&month) || hour > 23 || minute > 59 {
        return None;
    }
    let months = month_days(year);
    let index = (month - 1) as usize;
    if !(1..=months[index]).contains(&day) {
        return None;
    }
    let days = (1970..year).map(|y| 365 + u64::from(leap(y))).sum::<u64>()
        + months[..index].iter().sum::<u64>()
        + day
        - 1;
    (days * DAY + hour * 3600 + minute * 60).checked_sub(SHANGHAI)
}

fn format_time(at: u64) -> String {
    let local = at + SHANGHAI;
    let mut days = local / DAY;
    let mut year = 1970;
    while days >= 365 + u64::from(leap(year)) {
        days -= 365 + u64::from(leap(year));
        year += 1;
    }
    let mut month = 1;
    for length in month_days(year) {
        if days < length {
            break;
        }
        days -= length;
        month += 1;
    }
    let (hour, minute) = (local % DAY / 3600, local % 3600 / 60);
    format!("{year}-{month:02}-{:02} {hour:02}:{minute:02}", days + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shanghai_dates_and_relative_times() {
        assert_eq!(parse_date("2026-12-01", "14:00"), Some(1_796_104_800));
        for date in ["2024-02-29", "2026-12-31", "2100-03-01"] {
            let at = parse_date(date, "23:59").unwrap();
            assert_eq!(format_time(at), format!("{date} 23:59"));
        }
        assert_eq!(parse_date("2100-02-29", "08:00"), None);
        assert_eq!(parse_date("2026-12-01", "24:00"), None);
        assert_eq!(parse_time("10m 评审", 200), Some((800, "评审")));
        assert_eq!(parse_time("0m 评审", 200), None);
    }
}
