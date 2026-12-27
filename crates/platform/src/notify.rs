//! Notifications that other apps show.
use crate::sqlite::Db;
use crate::Post;
use smooth_core::looks::Looks;
use smooth_core::toast::{face, lines, link, Face};
use std::collections::HashSet;
use std::ffi::CStr;
use std::fs::File;
use std::path::PathBuf;
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::time::{Duration, Instant, SystemTime};
use windows::core::*;
use windows::Win32::System::SystemInformation::{GetSystemTimeAsFileTime, GetTickCount64};
use windows::UI::Notifications::Management::*;
use windows::UI::Notifications::*;

#[derive(Clone, Debug, PartialEq)]
pub struct Note {
    pub id: u32,
    pub app: String,
    pub aumid: String,
    pub title: String,
    pub body: String,
    /// Seconds since 1970, UTC.
    pub at: i64,
    pub face: Option<Face>,
    /// Where a click leads, when the notification says so itself.
    pub link: Option<String>,
}
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// Windows does not let us read them.
    Denied,
    /// Everything there is, and which of it is new.
    All(Vec<Note>, Vec<u32>),
}
#[derive(Clone, Copy, Debug)]
pub enum Cmd {
    Look,
    Remove(u32),
    Clear,
}

/// The list that Windows itself keeps.
fn database() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join(r"Microsoft\Windows\Notifications\wpndatabase.db"))
}
type Stamp = (u64, SystemTime);
/// Changes whenever a notification comes or goes, and costs next to nothing to ask for. The time in the
/// folder lags behind, only an open file tells the real one.
fn stamp() -> Option<(Stamp, Option<Stamp>)> {
    let of = |p: PathBuf| {
        let m = File::open(p).ok()?.metadata().ok()?;
        Some((m.len(), m.modified().ok()?))
    };
    let db = database()?;
    // New entries go to a second file first, which is not always there.
    Some((of(db.clone())?, of(db.with_extension("db-wal"))))
}

const FALLBACK_COOLDOWN: Duration = Duration::from_secs(30);

fn fallback_due(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|t| now.saturating_duration_since(t) >= FALLBACK_COOLDOWN)
}

fn now_filetime() -> i64 {
    let now = unsafe { GetSystemTimeAsFileTime() };
    ((now.dwHighDateTime as u64) << 32 | now.dwLowDateTime as u64) as i64
}

fn boot_filetime(now_ft: i64) -> i64 {
    now_ft.saturating_sub((unsafe { GetTickCount64() } * 10_000) as i64)
}

fn active_row(expiry: i64, boot_id: i64, expires_on_reboot: bool, now_ft: i64, boot_ft: i64) -> bool {
    let not_expired = expiry <= 0 || expiry > now_ft;
    // Allow 60 s tolerance for startup boot-timestamp skew.
    let same_boot = !expires_on_reboot || boot_id <= 0 || boot_id.saturating_add(600_000_000) >= boot_ft;
    not_expired && same_boot
}

fn parse_rows(rows: Vec<Vec<String>>, known: &[Note], now_ft: i64, boot_ft: i64, mut resolve_sender: impl FnMut(&str) -> String) -> (Vec<u32>, Vec<Note>) {
    let mut all_ids = vec![];
    let mut notes = vec![];
    for row in rows {
        let Ok([id, xml, sender, arrival, expiry, boot_id, expires_on_reboot]) = <[String; 7]>::try_from(row) else {
            continue;
        };
        let Ok(id) = id.parse::<u32>() else { continue };
        let expiry = expiry.parse::<i64>().unwrap_or(0);
        let boot_id = boot_id.parse::<i64>().unwrap_or(0);
        let expires_on_reboot = matches!(expires_on_reboot.trim(), "1" | "true" | "TRUE") || expires_on_reboot.trim().parse::<i64>().is_ok_and(|v| v != 0);
        if !active_row(expiry, boot_id, expires_on_reboot, now_ft, boot_ft) {
            continue;
        }
        all_ids.push(id);
        let mut lines = lines(&xml);
        let title = if lines.is_empty() { String::new() } else { lines.remove(0) };
        let app = known.iter().find(|n| n.aumid == sender).map_or_else(|| resolve_sender(&sender), |n| n.app.clone());
        notes.push(Note { id, app, aumid: sender, title, body: lines.join("\n"), at: arrival.parse::<i64>().unwrap_or(0) / 10_000_000 - 11_644_473_600, face: face(&xml), link: link(&xml) });
    }
    (all_ids, notes)
}

/// Read all active toast notifications directly from the database that Windows keeps.
/// Asking `UserNotificationListener::GetNotificationsAsync` causes `WpnUserService` to rewrite
/// `wpndatabase.db`/`-wal`, which looks like a change on the next tick and loops continuously.
/// `None` when the database cannot be read or its layout changed.
fn read_all(known: &[Note]) -> Option<(Vec<u32>, Vec<Note>)> {
    const ALL: &CStr =
        c"SELECT n.Id, n.Payload, h.PrimaryId, n.ArrivalTime, n.ExpiryTime, n.BootId, n.ExpiresOnReboot FROM Notification n JOIN NotificationHandler h ON h.RecordId = n.HandlerId WHERE n.Type = 'toast' ORDER BY n.ArrivalTime DESC";
    let db = Db::open(&database()?)?;
    let rows = db.rows(ALL, 0)?;
    let now_ft = now_filetime();
    let boot_ft = boot_filetime(now_ft);
    Some(parse_rows(rows, known, now_ft, boot_ft, crate::apps::sender_name))
}
/// The official way, in case the other one stops working.
fn ask(n: &UserNotification) -> Result<Note> {
    // Windows does not say who sent it when the program was not installed as a package.
    let info = n.AppInfo().ok();
    let mut lines = vec![];
    for b in n.Notification()?.Visual()?.Bindings()? {
        for t in b.GetTextElements()? {
            let t = t.Text()?.to_string();
            if !t.trim().is_empty() {
                lines.push(t.trim().to_string());
            }
        }
    }
    let title = if lines.is_empty() { String::new() } else { lines.remove(0) };
    Ok(Note {
        id: n.Id()?,
        app: info.as_ref().and_then(|i| i.DisplayInfo().ok()?.DisplayName().ok()).map(|s| s.to_string()).unwrap_or_default(),
        aumid: info.and_then(|i| i.AppUserModelId().ok()).map(|s| s.to_string()).unwrap_or_default(),
        title,
        body: lines.join("\n"),
        at: n.CreationTime()?.UniversalTime / 10_000_000 - 11_644_473_600,
        face: None,
        link: None,
    })
}

/// Removing or clearing a notification through the listener does not always take: Windows keeps handing
/// the same ones back, so they would reappear. We remember the ids the user got rid of and leave them out
/// until Windows drops them for good. `present` are the ids it lists now; `cleared` means the user just
/// cleared everything.
fn still_gone(gone: &mut HashSet<u32>, present: &[u32], cleared: bool) {
    if cleared {
        gone.extend(present.iter().copied());
    }
    // Once Windows forgets one, so do we, so a later notification may reuse its id.
    gone.retain(|id| present.contains(id));
}

pub fn start(post: Post<Event>) -> Sender<Cmd> {
    let (tx, rx) = channel();
    crate::util::thread("notifications", move || {
        let Ok(l) = UserNotificationListener::Current() else { return post(Event::Denied) };
        let allowed = |s: Result<UserNotificationListenerAccessStatus>| s.is_ok_and(|s| s == UserNotificationListenerAccessStatus::Allowed);
        if !allowed(l.GetAccessStatus()) && !allowed(l.RequestAccessAsync().and_then(|a| a.join())) {
            post(Event::Denied);
        }
        let mut last: Vec<Note> = vec![];
        let mut seen: Option<HashSet<u32>> = None;
        // The ones the user removed or cleared, kept out until Windows stops listing them.
        let mut gone: HashSet<u32> = HashSet::new();
        // Still to be done, if the look right after it fails.
        let (mut cleared, mut forced) = (false, false);
        let mut last_fallback: Option<Instant> = None;
        let mut looks = Looks::default();
        loop {
            // The change event only works for packaged apps, so look every now and then. Reading the database
            // directly avoids triggering WpnUserService writes on every poll.
            match rx.recv_timeout(Duration::from_millis(1500)) {
                Ok(Cmd::Remove(id)) => {
                    let _ = l.RemoveNotification(id);
                    gone.insert(id);
                    forced = true;
                    looks.again();
                }
                Ok(Cmd::Clear) => {
                    let _ = l.ClearNotifications();
                    (cleared, forced) = (true, true);
                    looks.again();
                }
                Ok(Cmd::Look) => looks.again(),
                Err(RecvTimeoutError::Timeout) => {}
                Err(_) => break,
            }
            // Before the look: what is written during it counts for the next one.
            if !looks.due(stamp()) {
                continue;
            }
            if !allowed(l.GetAccessStatus()) {
                looks.again();
                continue;
            }
            let (ids, mut now) = match read_all(&last) {
                Some(pair) => pair,
                None => {
                    let now_at = Instant::now();
                    if !forced && !fallback_due(last_fallback, now_at) {
                        continue;
                    }
                    last_fallback = Some(now_at);
                    let Ok(list) = l.GetNotificationsAsync(NotificationKinds::Toast).and_then(|a| a.join()) else {
                        looks.again();
                        continue;
                    };
                    let ids: Vec<u32> = (&list).into_iter().filter_map(|n| n.Id().ok()).collect();
                    let notes: Vec<Note> = list.into_iter().filter_map(|n| ask(&n).ok()).collect();
                    (ids, notes)
                }
            };
            still_gone(&mut gone, &ids, cleared);
            cleared = false;
            forced = false;
            now.retain(|n| (!n.title.is_empty() || !n.body.is_empty()) && !gone.contains(&n.id));
            now.sort_by_key(|n| std::cmp::Reverse(n.at));
            let ids: HashSet<u32> = now.iter().map(|n| n.id).collect();
            // What was there before we started is not news.
            let new = seen.as_ref().map_or(vec![], |s| ids.difference(s).copied().collect());
            seen = Some(ids);
            if now != last {
                last = now.clone();
                post(Event::All(now, new));
            }
        }
    });
    tx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleared_notifications_stay_gone_until_windows_drops_them() {
        let mut gone = HashSet::new();
        // The user clears while 1, 2 and 3 are listed: all are remembered.
        still_gone(&mut gone, &[1, 2, 3], true);
        assert_eq!(gone, HashSet::from([1, 2, 3]));
        // Windows keeps handing the same ones back: still left out, so the reopened panel is empty.
        still_gone(&mut gone, &[3, 2, 1], false);
        assert_eq!(gone, HashSet::from([1, 2, 3]));
        // Windows finally drops 2: forgotten, the other two stay out.
        still_gone(&mut gone, &[1, 3], false);
        assert_eq!(gone, HashSet::from([1, 3]));
        // A genuinely new notification is not held back.
        still_gone(&mut gone, &[1, 3, 4], false);
        assert!(!gone.contains(&4));
        // Once they all leave, nothing is remembered and an id may be reused.
        still_gone(&mut gone, &[], false);
        assert!(gone.is_empty());
    }

    #[test]
    fn one_removed_notification_does_not_come_back() {
        // The user dismissed 7 while 7 and 8 were listed.
        let mut gone = HashSet::from([7]);
        still_gone(&mut gone, &[7, 8], false);
        assert!(gone.contains(&7), "held back while Windows still lists it");
        still_gone(&mut gone, &[8], false);
        assert!(gone.is_empty(), "forgotten once Windows drops it");
    }

    #[test]
    fn active_row_filters_expired_and_pre_boot_notifications() {
        let now_ft = 10_000_000_000i64;
        let boot_ft = 5_000_000_000i64;
        assert!(active_row(0, 0, false, now_ft, boot_ft), "no expiry stays active");
        assert!(active_row(now_ft + 1, boot_ft, true, now_ft, boot_ft), "future expiry and current boot");
        assert!(!active_row(now_ft - 1, boot_ft, false, now_ft, boot_ft), "past expiry dropped");
        assert!(active_row(0, boot_ft - 500_000_000, true, now_ft, boot_ft), "within 60s boot skew tolerance");
        assert!(!active_row(0, boot_ft - 700_000_000, true, now_ft, boot_ft), "pre-boot notification dropped");
        assert!(active_row(0, boot_ft - 700_000_000, false, now_ft, boot_ft), "non-reboot-expiring stays");
    }

    #[test]
    fn parse_rows_builds_notes_reuses_sender_names_and_skips_inactive() {
        let now_ft = 134_000_000_000_000_000i64;
        let boot_ft = 133_999_000_000_000_000i64;
        let arrival = (11_644_473_600i64 + 1_700_000_000i64) * 10_000_000;
        let known = [Note { id: 1, app: "Known App".into(), aumid: "Known.App".into(), title: "Old".into(), body: String::new(), at: 0, face: None, link: None }];
        let rows = vec![
            vec![
                "10".into(),
                "<toast><visual><binding><text>Hi</text><text>Body</text></binding></visual></toast>".into(),
                "Known.App".into(),
                arrival.to_string(),
                "0".into(),
                "0".into(),
                "0".into(),
            ],
            vec![
                "11".into(),
                "<toast><visual><binding><text>Empty</text></binding></visual></toast>".into(),
                "New.App".into(),
                arrival.to_string(),
                (now_ft + 100).to_string(),
                boot_ft.to_string(),
                "true".into(),
            ],
            vec![
                "12".into(),
                "<toast><visual><binding><text>Expired</text></binding></visual></toast>".into(),
                "Old.App".into(),
                arrival.to_string(),
                (now_ft - 10).to_string(),
                "0".into(),
                "0".into(),
            ],
            vec![
                "13".into(),
                "<toast><visual><binding><text>Rebooted</text></binding></visual></toast>".into(),
                "Old.App".into(),
                arrival.to_string(),
                "0".into(),
                (boot_ft - 900_000_000).to_string(),
                "1".into(),
            ],
            vec!["14".into(), "<toast><visual></visual></toast>".into(), "Blank.App".into(), arrival.to_string(), "0".into(), "0".into(), "0".into()],
            vec!["bad".into(), "ignored".into()],
        ];
        let mut resolved = vec![];
        let (ids, notes) = parse_rows(rows, &known, now_ft, boot_ft, |s| {
            resolved.push(s.to_string());
            format!("Resolved:{s}")
        });
        assert_eq!(ids, vec![10, 11, 14]);
        assert_eq!(resolved, vec!["New.App", "Blank.App"]);
        assert_eq!(notes[0].app, "Known App");
        assert_eq!(notes[0].title, "Hi");
        assert_eq!(notes[0].body, "Body");
        assert_eq!(notes[0].at, 1_700_000_000);
        assert_eq!(notes[1].app, "Resolved:New.App");
        assert_eq!(notes[1].title, "Empty");
    }

    #[test]
    fn fallback_respects_cooldown() {
        let start = Instant::now();
        assert!(fallback_due(None, start));
        assert!(!fallback_due(Some(start), start + Duration::from_secs(29)));
        assert!(fallback_due(Some(start), start + Duration::from_secs(30)));
    }
}
