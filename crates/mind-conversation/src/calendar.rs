//! Calendar + event prep -- add/remove events, ICS sync, upcoming spine, prep packets. Extracted from lib.rs.

use super::*;

impl super::ConversationEngine {
    pub(crate) async fn load_calendar(&self) -> Vec<serde_json::Value> {
        self.memory
            .profile_get("calendar_events")
            .await
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub(crate) async fn save_calendar(&self, evs: &[serde_json::Value]) {
        let mut evs: Vec<serde_json::Value> = evs.to_vec();
        evs.sort_by_key(|e| {
            e.get("when_ms")
                .and_then(|x| x.as_i64())
                .unwrap_or(i64::MAX)
        });
        if evs.len() > 400 {
            evs.truncate(400); // bound growth (soonest-first, far future trimmed)
        }
        let _ = self
            .memory
            .profile_set(
                "calendar_events",
                &serde_json::to_string(&evs).unwrap_or_else(|_| "[]".into()),
            )
            .await;
    }

    /// `ym calendar add Dinner with Sam on July 4` — title before the last " on ", date after
    /// (falls back to any date found in the whole text). Stored in the substrate.
    pub async fn calendar_add(&self, text: &str) -> String {
        let text = text.trim();
        let today = local_now();
        let (mut title, when) = match text.to_lowercase().rfind(" on ") {
            Some(i) if parse_text_date_ms(&text[i + 4..], &today).is_some() => (
                text[..i].trim().to_string(),
                parse_text_date_ms(&text[i + 4..], &today),
            ),
            _ => (text.to_string(), parse_text_date_ms(text, &today)),
        };
        // Optional clock time ("at 6pm" / "at 18:30"): applied to the parsed date, or to today when
        // only a time is given (rolling to tomorrow if that moment already passed).
        let time = parse_time_hm(text);
        let when = match (when, time) {
            (Some(ms), Some((h, m))) => chrono::DateTime::from_timestamp_millis(ms)
                .map(|t| t.with_timezone(today.offset()).date_naive())
                .and_then(|d| d.and_hms_opt(h, m, 0))
                .and_then(|dt| dt.and_local_timezone(*today.offset()).single())
                .map(|t| t.timestamp_millis())
                .or(Some(ms)),
            (None, Some((h, m))) => {
                let mut dt = today.date_naive().and_hms_opt(h, m, 0);
                if let Some(d) = dt {
                    if d.and_local_timezone(*today.offset())
                        .single()
                        .is_some_and(|t| t.timestamp_millis() <= today.timestamp_millis())
                    {
                        dt = (today.date_naive() + chrono::Duration::days(1)).and_hms_opt(h, m, 0);
                    }
                }
                dt.and_then(|d| d.and_local_timezone(*today.offset()).single())
                    .map(|t| t.timestamp_millis())
            }
            (ms, None) => ms,
        };
        if time.is_some() {
            if let Some(j) = title.to_lowercase().rfind(" at ") {
                if parse_time_hm(&title).is_some() {
                    title = title[..j].trim().to_string();
                }
            }
        }
        let Some(ms) = when else {
            return "I couldn't find a date or time in that — try `ym calendar add Dinner with Sam on July 4 at 7pm`.".to_string();
        };
        if title.len() < 2 {
            return "What's the event? e.g. `ym calendar add Dentist on July 9`.".to_string();
        }
        let mut evs = self.load_calendar().await;
        evs.push(serde_json::json!({
            "id": chrono::Utc::now().timestamp_millis(),
            "title": title,
            "when_ms": ms,
            "source": "user",
        }));
        self.save_calendar(&evs).await;
        let date = chrono::DateTime::from_timestamp_millis(ms)
            .map(|t| {
                t.with_timezone(today.offset())
                    .format("%A, %B %-d")
                    .to_string()
            })
            .unwrap_or_default();
        format!("📅 Added: {title} — {date}. It'll show in the morning briefing and I'll bring it up around the day.")
    }

    /// Everything time-shaped in the next `days`, unified: calendar events (yours + external),
    /// people key dates, and reminder deadlines. Returns (ms, line) sorted soonest-first.
    /// Rows for the next-N-days panel: `(when_ms, label, dismissable_task_id)`.
    ///
    /// The third element is what makes a row ACTIONABLE. Only reminders carry one — a calendar
    /// event or a birthday is a fact about the world, not a commitment the mind is holding, so
    /// there is nothing to dismiss. A `None` row must render without a dismiss control rather
    /// than with one that fails.
    /// E.SPINE1: the `upcoming` tool's answer -- every item in the next `days`, then the open
    /// reminders that carry no date. No cap: a partial list reads as the whole.
    pub(crate) async fn upcoming_list(&self, days: i64, ctx: &mind_types::AccessContext) -> String {
        // E.CAL1 (541: the desktop calendar's trip reminder missed 8 of 8): the calendar the person
        // keeps on this desktop belongs to calendar-service -- read it, never copy it.
        let desk = if self.desktop_attached() { Some(self.desktop_calendar_lines(days).await) } else { None };
        // E.CAL3b (541 A8: "the only upcoming calendar item … scheduled for today", at 23:1x, past its
        // "(already past)" label): what is past is not upcoming, so it is not offered.
        let desk = desk.map(|read| read.map(|lines| lines.into_iter().filter(|l| !l.starts_with("earlier today ")).collect::<Vec<_>>()));
        let spine = self.with_told(self.upcoming_spine(days).await, days, ctx).await;
        let dated: std::collections::HashSet<String> = spine.iter().filter_map(|(_, _, id)| id.clone()).collect();
        let (reminders, _) = self.split_tasks().await;
        let undated: Vec<&Task> = reminders.iter().filter(|t| !dated.contains(&t.id) && t.due_ms.is_none()).collect();
        // E.REM2: "tomorrow" needs today -- 541 called today's items tomorrow's.
        let today = format!("Today is {}.", local_now().format("%a %-d %b"));
        let calendar = match &desk {
            Some(Ok(lines)) if !lines.is_empty() => format!("\nOn your calendar:{}", lines.iter().map(|l| format!("\n- {l}")).collect::<String>()),
            Some(Ok(_)) => "\nOn your calendar: nothing.".to_string(),
            // E.CAL1b (541: "Nothing is scheduled for this week", then the calendar went unread):
            // what could not be read comes first, and nothing below may be called the whole week.
            Some(Err(())) => "\nThe desktop calendar could not be read, so what is on it is unknown -- say that first. \
Only the reminders I keep are below."
                .to_string(),
            None => String::new(),
        };
        let unread = matches!(desk, Some(Err(())));
        if spine.is_empty() && undated.is_empty() {
            if unread {
                return format!("{today}{calendar}\nNo reminders of mine in the next {days} days, and none open.");
            }
            let other = if desk.is_some() { "Nothing else" } else { "Nothing" };
            return format!("{today}{calendar}\n{other} in the next {days} days, and no open reminders.");
        }
        // E.CAL2c (541: "Nothing is scheduled for you this week. The only event … is today at 18:00"):
        // beside a calendar that lists events, this section is only the reminders I keep.
        let listed = matches!(&desk, Some(Ok(lines)) if !lines.is_empty());
        let scoped = unread || listed;
        let mut out = if scoped {
            format!("{today}{calendar}\nMy reminders, next {days} days:")
        } else {
            format!("{today}{calendar}\nNext {days} days:")
        };
        if spine.is_empty() {
            out.push_str(if scoped { " none." } else { " nothing dated." });
        }
        for (_, line, _) in &spine {
            out.push_str(&format!("\n- {line}"));
        }
        if !undated.is_empty() {
            out.push_str("\nOpen reminders with no date:");
            for t in undated {
                out.push_str(&format!("\n- {}", t.description));
            }
        }
        out
    }

    /// #60: what is on for a calendar period -- "this week" is Monday to Sunday, past days included --
    /// read from the desktop calendar with `events_between(from, to)` for exactly that range, beside
    /// the reminders and dates the Mind holds inside it. The answer names the dates it covers.
    pub(crate) async fn period_list(&self, range: &crate::period::DateRange, ctx: &mind_types::AccessContext) -> String {
        let offset = *local_now().offset();
        let edge = |d: chrono::NaiveDate, end: bool| {
            let t = if end { d.and_hms_opt(23, 59, 59) } else { d.and_hms_opt(0, 0, 0) };
            t.and_then(|t| t.and_local_timezone(offset).single()).map_or(0, |t| t.timestamp_millis())
        };
        let (floor, horizon) = (edge(range.from, false), edge(range.to, true));
        let desk = if self.desktop_attached() { Some(self.desktop_calendar_between(range.from, range.to).await) } else { None };
        let spine = self.with_told_between(self.spine_between(floor, horizon).await, floor, horizon, ctx).await;
        let today = format!("Today is {}.", local_now().format("%a %-d %b"));
        let mut out = format!("{today}\nCovering {} (calendar days, past ones included).", range.label);
        match &desk {
            Some(Ok(lines)) if !lines.is_empty() => {
                out.push_str("\nOn your calendar:");
                lines.iter().for_each(|l| out.push_str(&format!("\n- {l}")));
            }
            Some(Ok(_)) => out.push_str("\nOn your calendar: nothing."),
            Some(Err(())) => out.push_str("\nThe desktop calendar could not be read, so what is on it is unknown -- say that first."),
            None => {}
        }
        let scoped = desk.is_some();
        if spine.is_empty() {
            if !scoped {
                out.push_str("\nNothing is on for that period.");
            }
        } else {
            out.push_str(if scoped { "\nMy reminders and dates in that period:" } else { "\nIn that period:" });
            for (_, line, _) in &spine {
                out.push_str(&format!("\n- {line}"));
            }
        }
        out
    }

    /// E.CAL1: the desktop calendar's events in the next `days`, as lines -- `Err` when it cannot be
    /// read. calendar-service starts on demand: on "no socket" it is started ONCE, then asked again.
    async fn desktop_calendar_lines(&self, days: i64) -> std::result::Result<Vec<String>, ()> {
        let today = local_now().date_naive();
        self.desktop_calendar_between(today, today + chrono::Duration::days(days)).await
    }

    /// #60: the desktop calendar's events from `from` to `to`, inclusive -- `events_between` over a
    /// calendar-week range, past days included.
    async fn desktop_calendar_between(&self, from: chrono::NaiveDate, to: chrono::NaiveDate) -> std::result::Result<Vec<String>, ()> {
        let (from, to) = (from.format("%Y-%m-%d").to_string(), to.format("%Y-%m-%d").to_string());
        // E.CAL4 (520 at 2299, turn 1165: "unknown action 'list_events'; this app offers: ...
        // events_between ..."): the action the Calendar app's own describe offers.
        let ask = calendar_read(CALENDAR_READ, &from, &to);
        let mut obs = Box::pin(self.run_agent_tool(crate::desktop::ACT, &ask)).await;
        if obs.to_lowercase().contains("no socket") {
            let start = serde_json::json!({"app": "shell", "action": "start_service", "args": {"name": "calendar"}});
            let _ = Box::pin(self.run_agent_tool(crate::desktop::ACT, &start)).await;
            obs = Box::pin(self.run_agent_tool(crate::desktop::ACT, &ask)).await;
        }
        if obs.contains("unknown action") {
            eprintln!("[calendar] the desktop calendar refused {CALENDAR_READ}: unknown action -- trying {CALENDAR_READ_OLD}");
            // Older builds' calendar-service (E.CAL1) answered list_events.
            obs = Box::pin(self.run_agent_tool(crate::desktop::ACT, &calendar_read(CALENDAR_READ_OLD, &from, &to))).await;
            if obs.contains("unknown action") {
                eprintln!("[calendar] the desktop calendar refused {CALENDAR_READ_OLD} too: unknown action");
            }
        }
        calendar_event_lines(&obs)
    }

    /// E.SPINE3 (541: "Arun's birthday is on Tuesday 20 October" went to `remember`, and "what's
    /// coming up this week?" said nothing was): the dated things the person TOLD me, in the next
    /// `days`, as `upcoming` rows -- read with the speaker's own context, so a member never sees the
    /// primary's private dates. Never the Mind's own hypotheses or inferences.
    pub(crate) async fn told_dates(&self, days: i64, ctx: &mind_types::AccessContext) -> Vec<(i64, String)> {
        let now = local_now().timestamp_millis();
        self.told_dates_between(now - 86_400_000 / 2, now + days * 86_400_000, ctx).await
    }

    /// #60: the same over `floor..=horizon` (epoch ms).
    pub(crate) async fn told_dates_between(&self, floor: i64, horizon: i64, ctx: &mind_types::AccessContext) -> Vec<(i64, String)> {
        const MONTHS: &str = "january february march april MAY june july august september october november december";
        let today = local_now();
        let Ok(beliefs) = self.memory.beliefs_matching_n(MONTHS, 200, ctx).await else { return Vec::new() };
        let mut out = Vec::new();
        for b in beliefs {
            // Told only: the Mind's hypotheses are `dmn`/inferred, never told (E.MEM3's classes).
            if Self::epistemic_class(&b.provenance) != "told" {
                continue;
            }
            let Some(ms) = parse_text_date_ms(&b.statement, &today) else { continue };
            if ms < floor || ms > horizon {
                continue;
            }
            let when = chrono::DateTime::from_timestamp_millis(ms)
                .map(|t| t.with_timezone(today.offset()).format("%a %b %-d").to_string())
                .unwrap_or_default();
            let mut short: String = b.statement.trim().chars().take(90).collect();
            if b.statement.trim().chars().count() > 90 {
                short.push('\u{2026}');
            }
            out.push((ms, format!("{when}: {short}")));
        }
        out
    }

    /// E.SPINE3: `spine` with the told dates merged in. One that names the same day and shares a
    /// name with a row already there (a task and a told belief for one birthday) is the same
    /// occasion, so it is not added twice.
    pub(crate) async fn with_told(
        &self,
        spine: Vec<(i64, String, Option<String>)>,
        days: i64,
        ctx: &mind_types::AccessContext,
    ) -> Vec<(i64, String, Option<String>)> {
        let now = local_now().timestamp_millis();
        self.with_told_between(spine, now - 86_400_000 / 2, now + days * 86_400_000, ctx).await
    }

    /// #60: `with_told` over `floor..=horizon` (epoch ms).
    pub(crate) async fn with_told_between(
        &self,
        mut spine: Vec<(i64, String, Option<String>)>,
        floor: i64,
        horizon: i64,
        ctx: &mind_types::AccessContext,
    ) -> Vec<(i64, String, Option<String>)> {
        let offset = *local_now().offset();
        let day = |ms: i64| chrono::DateTime::from_timestamp_millis(ms).map(|t| t.with_timezone(&offset).date_naive());
        let names = |line: &str| -> std::collections::HashSet<String> {
            line.split_once(": ")
                .map_or(line, |(_, rest)| rest)
                .split(|c: char| !c.is_alphanumeric())
                .filter(|w| w.chars().count() >= 4 && w.chars().next().is_some_and(char::is_uppercase))
                .map(str::to_lowercase)
                .collect()
        };
        for (ms, line) in self.told_dates_between(floor, horizon, ctx).await {
            let mine = names(&line);
            let same = spine.iter().any(|(m, l, _)| day(*m) == day(ms) && !names(l).is_disjoint(&mine));
            if !same {
                spine.push((ms, line, None));
            }
        }
        spine.sort_by_key(|(ms, _, _)| *ms);
        spine
    }

    pub(crate) async fn upcoming_spine(&self, days: i64) -> Vec<(i64, String, Option<String>)> {
        let now = local_now().timestamp_millis();
        self.spine_between(now - 86_400_000 / 2, now + days * 86_400_000).await
    }

    /// #60: the spine over `floor..=horizon` (epoch ms). `upcoming_spine` is this from half a day ago
    /// to `days` ahead; a calendar week is this from its Monday to its Sunday.
    pub(crate) async fn spine_between(&self, floor: i64, horizon: i64) -> Vec<(i64, String, Option<String>)> {
        let today = local_now();
        let now = today.timestamp_millis();
        let mut out: Vec<(i64, String, Option<String>)> = Vec::new();
        for e in self.load_calendar().await {
            let ms = e.get("when_ms").and_then(|x| x.as_i64()).unwrap_or(0);
            if ms >= floor && ms <= horizon {
                let title = e.get("title").and_then(|x| x.as_str()).unwrap_or("?");
                let src = if e.get("source").and_then(|x| x.as_str()) == Some("ics") {
                    " (ext)"
                } else {
                    ""
                };
                let when = chrono::DateTime::from_timestamp_millis(ms)
                    .map(|t| {
                        t.with_timezone(today.offset())
                            .format("%a %b %-d")
                            .to_string()
                    })
                    .unwrap_or_default();
                out.push((ms, format!("{when}: {title}{src}"), None));
            }
        }
        // People's key dates on the days of the range, past days included (#60). A date has a day, not
        // a time: it sits at local noon, and the range's edges keep their time of day.
        let day_of = |ms: i64| chrono::DateTime::from_timestamp_millis(ms).map(|t| t.with_timezone(today.offset()).date_naive());
        if let (Some(from_day), Some(to_day)) = (day_of(floor), day_of(horizon)) {
            for (name, label, date, mmdd) in self.people_dates_between(from_day, to_day).await {
                let noon = date.and_hms_opt(12, 0, 0).and_then(|t| t.and_local_timezone(*today.offset()).single()).map_or(now, |t| t.timestamp_millis());
                // The range's own edges still cut: a day that ends past the horizon's time is not in it.
                if noon >= floor && noon <= horizon {
                    out.push((noon, format!("{mmdd}: {name}'s {label}"), None));
                }
            }
        }
        let (reminders, _) = self.split_tasks().await;
        for t in &reminders {
            if let Some(ms) = t
                .due_ms
                .map(|m| m as i64)
                .or_else(|| parse_text_date_ms(&t.description, &today))
            {
                // A reminder whose date has PASSED is not upcoming. This branch had only the upper
                // bound while the calendar branch above had both, so reminders from any distance in
                // the past sat under "Next 7 days" — live on 2026-08-13 the panel showed six items
                // dated 8–17 July, in_days -36 to -28. The client compounded it by rendering every
                // non-positive in_days as "today", so month-old commitments read as due now. Same
                // half-day floor as events: something due this morning is still worth seeing tonight.
                if ms >= floor && ms <= horizon {
                    let mut short: String = t.description.chars().take(90).collect();
                    if t.description.chars().count() > 90 {
                        short.push('…'); // a silent mid-phrase cut ("…by July 1") reads as wrong data
                    }
                    let when = chrono::DateTime::from_timestamp_millis(ms)
                        .map(|x| {
                            x.with_timezone(today.offset())
                                .format("%a %b %-d")
                                .to_string()
                        })
                        .unwrap_or_default();
                    out.push((ms, format!("{when}: ⏰ {short}"), Some(t.id.clone())));
                }
            }
        }
        out.sort_by_key(|(ms, _, _)| *ms);
        // ONE OCCASION, ONE ROW. The three sources overlap by design — a birthday is in the people
        // registry AND usually has a reminder attached — so the panel showed "Alex's Mom's
        // birthday" twice, once as "08-13: …" and once as "Thu Aug 13: ⏰ …". Two rows for one fact
        // is the panel disagreeing with itself, which costs more trust than the row is worth.
        //
        // Same day + same subject = same occasion. The date prefix differs by source, so it is
        // stripped before comparing, and the remainder is matched on content words rather than
        // exactly — the two spellings of one birthday are never character-identical.
        // Every source writes "<date>: <subject>", so the subject is whatever follows the first
        // colon, minus the reminder bell.
        fn subject(line: &str) -> String {
            line.split_once(": ")
                .map_or(line, |(_, rest)| rest)
                .trim()
                .trim_start_matches('⏰')
                .trim()
                .to_string()
        }
        // Bucket by the LOCAL calendar date, not by UTC milliseconds. Dividing epoch ms by a day
        // splits the evening from the morning of the same local date: these two rows for one
        // birthday sat at 22:25 and 00:32 UTC — both local 13 August — and a UTC bucket called them
        // different days, so the duplicate survived. Same trap as `in_days` in surface.rs, made
        // again an hour after fixing it there; "which day is this" is never a division.
        let local_day = |ms: i64| -> Option<chrono::NaiveDate> {
            chrono::DateTime::from_timestamp_millis(ms)
                .map(|t| t.with_timezone(today.offset()).date_naive())
        };
        let mut deduped: Vec<(i64, String, Option<String>)> = Vec::new();
        for (ms, line, id) in out {
            let day = local_day(ms);
            let subj = subject(&line);
            if let Some(existing) = deduped
                .iter_mut()
                .find(|(m, l, _)| local_day(*m) == day && crate::task_similar(&subject(l), &subj))
            {
                // MERGE THE ID, don't just drop the duplicate. One occasion often arrives twice —
                // once as a people-date or calendar event (nothing to dismiss) and once as the
                // reminder the mind is actually carrying (dismissable). Which one sorts first is an
                // accident of milliseconds, so keeping only the first would randomly decide whether
                // the row can be dismissed at all. Whichever copy carries the id wins that field.
                if existing.2.is_none() {
                    existing.2 = id;
                }
                continue;
            }
            deduped.push((ms, line, id));
        }
        deduped
    }

    /// `ym calendar` — the unified 14-day view.
    pub async fn calendar_view(&self) -> String {
        let spine = self.upcoming_spine(14).await;
        if spine.is_empty() {
            return "📅 Nothing on the spine for the next 14 days. `ym calendar add <what> on <date>` — or `ym calendar connect <ics-url>` to bring your external calendar in.".to_string();
        }
        let mut out = String::from("📅 Next 14 days:");
        for (_, line, _) in spine.iter().take(14) {
            out.push_str(&format!("\n  • {line}"));
        }
        out
    }

    /// `ym calendar connect <ics-url>` — read-only external feed (Google Calendar's "secret iCal
    /// address" etc.). One URL, no OAuth. Refreshed periodically by the poll loop.
    pub async fn calendar_connect(&self, url: &str) -> String {
        let url = url.trim();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return "That doesn't look like a URL — paste your calendar's secret iCal address (Google Calendar → Settings → 'Secret address in iCal format').".to_string();
        }
        let _ = self.memory.profile_set("calendar_ics_url", url).await;
        let n = self.refresh_ics().await;
        format!("🔗 Connected. Pulled {n} upcoming event(s) from your external calendar — they'll show in `ym calendar` and the briefing, refreshed every few hours.")
    }

    /// Re-pull the external ICS feed (if connected): replaces all `source:"ics"` events with the
    /// fresh window. Read-only — we never write to the external calendar.
    pub async fn refresh_ics(&self) -> usize {
        let Some(url) = self
            .memory
            .profile_get("calendar_ics_url")
            .await
            .ok()
            .flatten()
        else {
            return 0;
        };
        let Some(web) = &self.web else { return 0 };
        let Ok(body) = web.fetch(&url).await else {
            return 0;
        };
        let today = local_now();
        let now = today.timestamp_millis();
        let fresh = parse_ics_events(
            &body,
            *today.offset(),
            now - 86_400_000,
            now + 60 * 86_400_000,
        );
        let n = fresh.len();
        let mut evs: Vec<serde_json::Value> = self
            .load_calendar()
            .await
            .into_iter()
            .filter(|e| e.get("source").and_then(|x| x.as_str()) != Some("ics"))
            .collect();
        for (title, ms) in fresh {
            evs.push(
                serde_json::json!({ "id": ms, "title": title, "when_ms": ms, "source": "ics" }),
            );
        }
        self.save_calendar(&evs).await;
        n
    }

    /// Remove calendar events whose title matches (case-insensitive substring). The tool the
    /// open-house incident proved we owed the user: "please remove that date" must WORK from chat —
    /// the agent had no removal tool, so it confabulated success while the nudge engine kept firing.
    pub async fn calendar_remove(&self, text: &str) -> String {
        let q = text.trim().to_lowercase();
        if q.len() < 3 {
            return "Remove which event? e.g. `ym calendar remove open house`".to_string();
        }
        let evs = self.load_calendar().await;
        let (gone, keep): (Vec<_>, Vec<_>) = evs.into_iter().partition(|e| {
            e.get("title")
                .and_then(|x| x.as_str())
                .is_some_and(|t| t.to_lowercase().contains(&q))
        });
        if gone.is_empty() {
            return format!("No calendar event matches \"{}\".", text.trim());
        }
        self.save_calendar(&keep).await;
        let names: Vec<String> = gone
            .iter()
            .filter_map(|e| e.get("title").and_then(|x| x.as_str()).map(String::from))
            .collect();
        format!("🗑 Removed from the calendar: {}.", names.join(", "))
    }

    /// PRE-EVENT PREP, part 1 (cheap): calendar events starting within the lead window
    /// (YM_PREP_LEAD_MIN, default 90) that haven't been prepped — marked immediately (persisted)
    /// so each event preps exactly once, restart-safe. The poll loop composes+sends detached.
    /// L1d: the loop ledger's key for one event-prep opportunity — the EXACT persisted key
    /// (`title|start ms`, the one `events_prepped` stores), digested: two events starting at
    /// the same instant stay two opportunities.
    pub fn event_prep_key(title: &str, when_ms: i64) -> u64 {
        mind_observability::opportunity_key_digest(&format!("{title}|{when_ms}"))
    }

    /// L1d: the events that WOULD need prep now, read without marking anything — the ledger's
    /// opportunities (one per event, keyed by its start). `events_needing_prep` stays the act.
    pub async fn events_needing_prep_preview(&self) -> Vec<(String, i64)> {
        let lead_min: i64 = std::env::var("YM_PREP_LEAD_MIN")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(90);
        let now = local_now().timestamp_millis();
        let evs = self.load_calendar().await;
        let prepped: Vec<String> = self
            .memory
            .profile_get("events_prepped")
            .await
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let mut due = Vec::new();
        let mut listed: std::collections::HashSet<String> = Default::default();
        for e in &evs {
            let Some(ms) = e.get("when_ms").and_then(|x| x.as_i64()) else {
                continue;
            };
            let Some(title) = e.get("title").and_then(|x| x.as_str()) else {
                continue;
            };
            let key = format!("{title}|{ms}");
            let locally_done = self.prepped_local.lock().unwrap().contains(&key);
            if ms > now
                && ms - now <= lead_min * 60_000
                && !prepped.contains(&key)
                && !locally_done
                && listed.insert(key)
            {
                due.push((title.to_string(), ms));
            }
        }
        due
    }

    pub async fn events_needing_prep(&self) -> Vec<(String, i64)> {
        let lead_min: i64 = std::env::var("YM_PREP_LEAD_MIN")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(90);
        let now = local_now().timestamp_millis();
        let evs = self.load_calendar().await;
        let mut prepped: Vec<String> = self
            .memory
            .profile_get("events_prepped")
            .await
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let mut due = Vec::new();
        for e in &evs {
            let Some(ms) = e.get("when_ms").and_then(|x| x.as_i64()) else {
                continue;
            };
            let Some(title) = e.get("title").and_then(|x| x.as_str()) else {
                continue;
            };
            let key = format!("{title}|{ms}");
            let locally_done = self.prepped_local.lock().unwrap().contains(&key);
            if ms > now && ms - now <= lead_min * 60_000 && !prepped.contains(&key) && !locally_done
            {
                self.prepped_local.lock().unwrap().insert(key.clone());
                prepped.push(key);
                let _ = self.memory.record_episode("calendar-event").await;
                due.push((title.to_string(), ms));
            }
        }
        if !due.is_empty() {
            if prepped.len() > 200 {
                let cut = prepped.len() - 200;
                prepped.drain(0..cut);
            }
            let _ = self
                .memory
                .profile_set(
                    "events_prepped",
                    &serde_json::to_string(&prepped).unwrap_or_else(|_| "[]".into()),
                )
                .await;
        }
        due
    }

    /// PRE-EVENT PREP, part 2 (the JARVIS move): shortly before an event, pull what I know about
    /// the people/context involved — the small personal things a great assistant remembers — plus
    /// today's weather, and compose a short heads-up. The note nobody else can write, because
    /// nobody else holds the memories.
    pub async fn compose_event_prep(&self, title: &str, when_ms: i64) -> Option<String> {
        let now = local_now();
        let in_min = ((when_ms - now.timestamp_millis()) / 60_000).max(1);
        // Memories relevant to the event text (semantic recall over the typed store).
        let recalled = self
            .memory
            .recall_typed(
                mind_types::RecallQuery {
                    text: title.to_string(),
                    top_k: 6,
                    kind: None,
                },
                &mind_types::AccessContext::operator(mind_types::Purpose::serving_primary(
                    mind_types::Activity::Conversation,
                )),
            )
            .await
            .unwrap_or_default();
        let mut ctx = String::new();
        for r in recalled.iter().take(6) {
            ctx.push_str(&format!(
                "- {}\n",
                r.item.text.chars().take(200).collect::<String>()
            ));
        }
        // People layer: anyone named in the event title brings their living profile along.
        let tl = title.to_lowercase();
        for p in self.load_people_profiles().await {
            let name = p.get("name").and_then(|x| x.as_str()).unwrap_or("");
            let hit = !name.is_empty() && tl.contains(&name.to_lowercase())
                || p.get("aliases")
                    .and_then(|x| x.as_array())
                    .is_some_and(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str())
                            .any(|al| al.len() > 2 && tl.contains(&al.to_lowercase()))
                    });
            if hit {
                let rel = p.get("relationship").and_then(|x| x.as_str()).unwrap_or("");
                let facts: Vec<&str> = p
                    .get("facts")
                    .and_then(|x| x.as_array())
                    .map(|a| a.iter().filter_map(|f| f.as_str()).collect())
                    .unwrap_or_default();
                ctx.push_str(&format!("About {name} ({rel}): {}\n", facts.join("; ")));
            }
        }
        // Practicals: today's weather, for the leave-early / bring-an-umbrella note.
        if let Some(w) = &self.weather {
            // No default town: with no place configured the weather note is simply left out.
            if let Some(place) = self.home_place().await {
                if let Ok(rep) = w.report(&place).await {
                    ctx.push_str(&format!("Weather now: {}\n", rep));
                }
            }
        }
        if ctx.trim().is_empty() {
            // Nothing personal to add — a bare reminder beats an LLM inventing substance.
            return Some(format!("🎗 Heads-up: {title} in {in_min} min."));
        }
        let prompt = format!(
            "Write a SHORT prep note (2-4 sentences, warm, no preamble) for the user's upcoming event \
             \"{title}\" starting in {in_min} minutes. Use ONLY the context below: weave in at most TWO \
             genuinely relevant personal details a great assistant would remember, and one practical note \
             (weather/timing) only if actually relevant. Do not invent anything.\n\n=== CONTEXT ===\n{ctx}"
        );
        let cfg = GenerationConfig {
            max_tokens: 260,
            ..GenerationConfig::default()
        };
        let body = self
            .inference
            .chat_grounded(
                vec![
                    ChatMessage::system(&self.persona()),
                    ChatMessage::user(&prompt),
                ],
                cfg,
            )
            .await
            .ok()?
            .text
            .trim()
            .to_string();
        Some(format!("🎗 {title} — in {in_min} min.\n\n{body}"))
    }
}

/// E.CAL1: the JSON array `calendar list_events` returns, as "Ddd D Mon HH:MM: title" lines (all-day
/// events without a time). `Err` when no array of events can be read from the result.
///
/// E.CAL1c (yantrik-os #833's `yos act` print): the summary, "accepted: …", the result as indented
/// JSON -- printed only when it is not empty -- then a `state: {…}` line whose `upcoming` array may
/// run past the asked range. So only the text before the state line is read, one JSON value at a
/// time from each `[`; with no array of titled events, an accepted act is an empty calendar.
pub(crate) fn calendar_event_lines(obs: &str) -> std::result::Result<Vec<String>, ()> {
    calendar_event_lines_at(obs, local_now().naive_local())
}

/// E.CAL2 (541: "Trip reminder -- Dallas tomorrow" at 18:00 TODAY was told as tomorrow, three times
/// of three): each day relative to `today`, and the title in quotes, so the title's own date words
/// are not read as the event's date. Read as of the start of `today`.
pub(crate) fn calendar_event_lines_on(obs: &str, today: chrono::NaiveDate) -> std::result::Result<Vec<String>, ()> {
    calendar_event_lines_at(obs, today.and_hms_opt(0, 0, 0).unwrap_or_default())
}

/// E.CAL3 (541: at 20:50, "your next scheduled item is today at 18:00"): as of `now`, so a timed
/// event earlier today says it is already past.
/// E.CAL4: the Calendar app's read of a date range, as its describe offers it --
/// `events_between(from, to)`, YYYY-MM-DD, inclusive, up to 62 days.
pub(crate) const CALENDAR_READ: &str = "events_between";
/// E.CAL1's action, which older builds' calendar-service answered.
pub(crate) const CALENDAR_READ_OLD: &str = "list_events";

/// E.CAL4: the call for `action` over `from`..=`to`, each action with its own argument names.
pub(crate) fn calendar_read(action: &str, from: &str, to: &str) -> serde_json::Value {
    let args = if action == CALENDAR_READ_OLD {
        serde_json::json!({"start_date": from, "end_date": to})
    } else {
        serde_json::json!({"from": from, "to": to})
    };
    serde_json::json!({"app": "calendar", "action": action, "args": args})
}

pub(crate) fn calendar_event_lines_at(obs: &str, now: chrono::NaiveDateTime) -> std::result::Result<Vec<String>, ()> {
    let today = now.date();
    let head = obs.split("state: {").next().unwrap_or(obs);
    // E.PRIV2 (yantrik-os #930 on 520: with Private mode on, the answer is `accepted`, `result: null`,
    // "Private mode is on; this app's contents are hidden."): hidden is not empty -- unreadable.
    // The envelope's KEYS and the OS's own sentences only -- an event titled "PRIVATE: dentist" or
    // "Tax withheld review" is a title, not Private mode.
    const MARKS: [&str; 5] = [
        "\"private\": true",
        "\"private\":true",
        "\"withheld\":",
        "Private mode is on; this app's contents are hidden",
        "has turned on Private mode",
    ];
    if MARKS.iter().any(|m| head.contains(m)) {
        return Err(());
    }
    let mut found: Option<Vec<serde_json::Value>> = None;
    let mut untitled = false;
    for (i, _) in head.match_indices('[') {
        let mut values = serde_json::Deserializer::from_str(&head[i..]).into_iter::<serde_json::Value>();
        let Some(Ok(serde_json::Value::Array(items))) = values.next() else { continue };
        if items.is_empty() {
            found.get_or_insert_with(Vec::new);
            continue;
        }
        if !items.iter().all(|e| e.is_object()) {
            continue;
        }
        if items.iter().all(|e| e.get("title").and_then(|t| t.as_str()).is_some()) {
            found = Some(items);
            break;
        }
        untitled = true;
    }
    let events = match found {
        Some(events) if !events.is_empty() || !untitled => events,
        None if !untitled && head.contains("accepted: True") => Vec::new(),
        _ => return Err(()),
    };
    let mut out = Vec::new();
    for e in events {
        let Some(title) = e.get("title").and_then(|t| t.as_str()) else { return Err(()) };
        let start = e.get("start").and_then(|t| t.as_str()).unwrap_or("");
        let all_day = e.get("is_all_day").and_then(|v| v.as_bool()).unwrap_or(false);
        let parsed = chrono::NaiveDateTime::parse_from_str(start, "%Y-%m-%dT%H:%M:%S").ok();
        let day = parsed.map(|t| match (t.date() - today).num_days() {
            -1 => "yesterday".to_string(),
            0 => "today".to_string(),
            1 => "tomorrow".to_string(),
            _ => t.format("%a %-d %b").to_string(),
        });
        let when = match (parsed, &day) {
            (Some(t), Some(_)) if !all_day && t.date() == today && t < now => format!("earlier today {} (already past)", t.format("%H:%M")),
            (Some(t), Some(day)) if !all_day => format!("{day} {}", t.format("%H:%M")),
            (_, Some(day)) => day.clone(),
            _ => start.to_string(),
        };
        // E.CAL2b (541: `today 18:00: "Trip reminder -- Dallas tomorrow"` was still told as
        // tomorrow): a title whose own date word is not the event's day says so.
        let note = day
            .as_deref()
            .and_then(|day| title_day_word(title).filter(|w| *w != day && !(*w == "tonight" && day == "today")))
            .map(|w| {
                let day = day.as_deref().unwrap_or("");
                let on = if ["yesterday", "today", "tomorrow"].contains(&day) { "" } else { "on " };
                format!(" -- its title says \"{w}\", but the event itself is {on}{day}")
            })
            .unwrap_or_default();
        out.push(format!("{when}: \"{title}\"{note}"));
    }
    Ok(out)
}

/// E.CAL2b: the relative day word a title carries as a whole word, if any.
fn title_day_word(title: &str) -> Option<&'static str> {
    let lower = title.to_lowercase();
    let words: Vec<&str> = lower.split(|c: char| !c.is_alphanumeric()).collect();
    ["today", "tonight", "tomorrow", "yesterday"].into_iter().find(|w| words.contains(w))
}

#[cfg(test)]
mod cal1_tests {
    use super::{calendar_event_lines_at, calendar_event_lines_on};

    /// E.PRIV2 (yantrik-os #930, observed on 520 at 9cbbb287): Private mode's answer is not an empty
    /// calendar; a real empty one still is; a title that says PRIVATE or withheld is just a title.
    #[test]
    fn private_mode_is_not_an_empty_calendar() {
        let at = chrono::NaiveDate::from_ymd_opt(2026, 10, 25).unwrap().and_hms_opt(9, 0, 0).unwrap();
        let envelope = r#"Done — {"jsonrpc":"2.0","result":{"accepted":true,"action_id":"calendar#3","app":"calendar","private":true,"result":null,"revision":"aa0b2576ec7e78bd","settled":true,"state":{"private":true},"summary":"Private mode is on; this app's contents are hidden.","withheld":"Private mode is on; what this action answered is not shown to this caller."},"id":1}
accepted: True, settled: True"#;
        assert_eq!(calendar_event_lines_at(envelope, at), Err(()), "Private mode read as an empty calendar");
        let door = "REFUSED — nothing was run. PRIVATE: the person has turned on Private mode. Nothing on this desktop is shown to agents or done for them until they turn it off. Nothing was run.";
        assert_eq!(calendar_event_lines_at(door, at), Err(()));
        let empty = "Done — Calendar\naccepted: True, settled: True\n[]";
        assert_eq!(calendar_event_lines_at(empty, at), Ok(Vec::new()), "a real empty calendar");
        let titles = r#"accepted: True
[{"title":"PRIVATE: dentist","start":"2026-10-25T10:00:00","is_all_day":false},{"title":"Tax withheld review","start":"2026-10-25T11:00:00","is_all_day":false}]"#;
        assert_eq!(calendar_event_lines_at(titles, at).map(|v| v.len()), Ok(2), "a title is not Private mode");
    }

    /// E.CAL4 (520 at 2299, turn 1165: `list_events` refused as an unknown action): the read is the
    /// action the Calendar app's own describe offers, and its real answers parse -- an empty week is
    /// an empty calendar, not one that could not be read.
    #[test]
    fn the_calendar_is_read_with_the_action_it_offers() {
        const DESCRIBE: &str = include_str!("../fixtures/desktop/describe_calendar_fold_d95f4444.txt");
        assert!(DESCRIBE.contains(&format!("act: {}(from, to)", super::CALENDAR_READ)), "the calendar no longer offers {}", super::CALENDAR_READ);
        assert_eq!(super::calendar_read(super::CALENDAR_READ, "2026-10-31", "2026-11-10")["args"], serde_json::json!({"from": "2026-10-31", "to": "2026-11-10"}));
        assert_eq!(super::calendar_read(super::CALENDAR_READ_OLD, "2026-10-31", "2026-11-10")["args"], serde_json::json!({"start_date": "2026-10-31", "end_date": "2026-11-10"}));
        let at = chrono::NaiveDate::from_ymd_opt(2026, 10, 20).unwrap().and_hms_opt(9, 0, 0).unwrap();
        let empty = include_str!("../fixtures/desktop/act_events_between_empty_2299.txt");
        assert_eq!(calendar_event_lines_at(empty, at), Ok(Vec::new()), "an empty week read as unreadable");
        let three = include_str!("../fixtures/desktop/act_events_between_three_2299.txt");
        let lines = calendar_event_lines_at(three, at).expect("the real events_between answer did not parse");
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("Lunch with Sam")), "{lines:?}");
    }

    /// E.CAL3 (541: "next scheduled item is today at 18:00", asked at 20:50).
    #[test]
    fn an_event_earlier_today_says_it_is_past() {
        let at_2050 = chrono::NaiveDate::from_ymd_opt(2026, 10, 16).unwrap().and_hms_opt(20, 50, 0).unwrap();
        let events = r#"[{"title":"Trip reminder - Dallas","start":"2026-10-16T18:00:00","is_all_day":false},{"title":"Call home","start":"2026-10-16T21:30:00","is_all_day":false},{"title":"Holiday","start":"2026-10-16T00:00:00","is_all_day":true},{"title":"Dentist","start":"2026-10-17T09:00:00","is_all_day":false}]"#;
        assert_eq!(
            calendar_event_lines_at(events, at_2050).unwrap(),
            vec![
                "earlier today 18:00 (already past): \"Trip reminder - Dallas\"".to_string(),
                "today 21:30: \"Call home\"".to_string(),
                "today: \"Holiday\"".to_string(),
                "tomorrow 09:00: \"Dentist\"".to_string(),
            ]
        );
    }

    /// The absolute cases read from 1 Oct, so no event below is today or tomorrow.
    fn calendar_event_lines(obs: &str) -> Result<Vec<String>, ()> {
        calendar_event_lines_on(obs, chrono::NaiveDate::from_ymd_opt(2026, 10, 1).unwrap())
    }

    #[test]
    fn list_events_json_becomes_lines_and_garbage_is_an_error() {
        let ok = r#"Done -- Calendar -- [{"id":"e1","title":"Trip reminder -- Dallas tomorrow","start":"2026-10-16T18:00:00","end":"2026-10-16T18:30:00","is_all_day":false},{"id":"e2","title":"Holiday","start":"2026-10-19T00:00:00","is_all_day":true}]"#;
        assert_eq!(
            calendar_event_lines(ok).unwrap(),
            vec!["Fri 16 Oct 18:00: \"Trip reminder -- Dallas tomorrow\" -- its title says \"tomorrow\", but the event itself is on Fri 16 Oct".to_string(), "Mon 19 Oct: \"Holiday\"".to_string()]
        );
        assert_eq!(calendar_event_lines("[]").unwrap(), Vec::<String>::new());
        assert!(calendar_event_lines("calendar is closed (no socket)").is_err());
        assert!(calendar_event_lines("[{\"no\": \"title\"}]").is_err());

        // E.CAL1c: as `yos act calendar list_events` prints it (yantrik-os #833).
        let printed = "Done \u{2014} Calendar \u{2014} 1 event in [16 Oct \u{2013} 23 Oct]\naccepted: True, settled: True\nrevision: 7\n[\n  {\n    \"id\": \"e1\",\n    \"title\": \"Trip reminder - Dallas tomorrow\",\n    \"start\": \"2026-10-16T18:00:00\",\n    \"end\": \"2026-10-16T18:30:00\",\n    \"is_all_day\": false\n  }\n]\nstate: {\"events\":2,\"upcoming\":[{\"id\":\"e9\",\"title\":\"Dentist\",\"start\":\"2026-11-30T09:00:00\"}]}\n";
        assert_eq!(calendar_event_lines(printed).unwrap(), vec!["Fri 16 Oct 18:00: \"Trip reminder - Dallas tomorrow\" -- its title says \"tomorrow\", but the event itself is on Fri 16 Oct".to_string()]);
        // Nothing in range: yos prints no result, and the state's `upcoming` is not this week.
        let empty = "Done \u{2014} Calendar \u{2014} no events in range\naccepted: True, settled: True\nstate: {\"events\":1,\"upcoming\":[{\"id\":\"e9\",\"title\":\"Dentist\",\"start\":\"2026-11-30T09:00:00\"}]}\n";
        assert_eq!(calendar_event_lines(empty).unwrap(), Vec::<String>::new());
        assert!(calendar_event_lines("Done \u{2014} Calendar\naccepted: False, settled: True\n").is_err(), "a refused act is not an empty calendar");

        // E.CAL2: on 16 Oct the 18:00 event is today's, whatever its title says.
        let on_16 = chrono::NaiveDate::from_ymd_opt(2026, 10, 16).unwrap();
        let three = r#"[{"title":"Trip reminder - Dallas tomorrow","start":"2026-10-16T18:00:00","is_all_day":false},{"title":"Dentist","start":"2026-10-17T09:00:00","is_all_day":false},{"title":"Holiday","start":"2026-10-19T00:00:00","is_all_day":true}]"#;
        assert_eq!(
            calendar_event_lines_on(three, on_16).unwrap(),
            vec![
                "today 18:00: \"Trip reminder - Dallas tomorrow\" -- its title says \"tomorrow\", but the event itself is today".to_string(),
                "tomorrow 09:00: \"Dentist\"".to_string(),
                "Mon 19 Oct: \"Holiday\"".to_string(),
            ]
        );
        // E.CAL2b: a title whose word is its day needs no note.
        let agree = r#"[{"title":"Dentist tomorrow","start":"2026-10-17T09:00:00","is_all_day":false},{"title":"Dinner tonight","start":"2026-10-16T19:00:00","is_all_day":false}]"#;
        assert_eq!(
            calendar_event_lines_on(agree, on_16).unwrap(),
            vec!["tomorrow 09:00: \"Dentist tomorrow\"".to_string(), "today 19:00: \"Dinner tonight\"".to_string()]
        );
    }
}
