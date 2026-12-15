//! Emissary -- festival/birthday/trip readiness packets + the ops board. Extracted from lib.rs.

use super::*;

/// Relationship words that mean "the person's partner" (registered by the person, never assumed).
const PARTNER_RELS: &[&str] = &["wife", "husband", "spouse", "partner", "fiancé", "fiancée", "fiance", "fiancee"];
/// Relationship words for a child in the household.
const CHILD_RELS: &[&str] = &["daughter", "son", "child", "kid"];

/// Name of the first registered person whose relationship is one of `rels` (exact match, case-insensitive).
pub(crate) fn registered_by_rels(rows: &[serde_json::Value], rels: &[&str]) -> Option<String> {
    rows.iter()
        .find(|p| {
            p.get("relationship")
                .and_then(|x| x.as_str())
                .map(|r| rels.contains(&r.trim().to_lowercase().as_str()))
                .unwrap_or(false)
        })
        .and_then(|p| p.get("name").and_then(|x| x.as_str()))
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty())
}

/// Festival prompt. The greeting section exists ONLY when a partner is registered; the model is
/// given the placeholder "dear" (names are filled locally, never sent to the public lane).
pub(crate) fn festival_prompt(title: &str, date_str: &str, child_clause: &str, has_partner: bool) -> String {
    let message = if has_partner {
        "2) MESSAGE: a 2-sentence warm festival greeting the person could send their partner.\n\
         Use NO personal names anywhere — write 'dear' for the partner. Label the sections STORY: and MESSAGE:."
    } else {
        "Use NO personal names anywhere. Label the section STORY:."
    };
    format!(
        "Write {} about {title} (a festival), observed on {date_str}:\n\
         1) STORY: a warm 120-word telling of the festival's story{child_clause}. Simple words, wonder, no fear.\n\
         {message}",
        if has_partner { "two things" } else { "one thing" }
    )
}

/// Birthday-card prompt addressed to the card's recipient by their registered relationship.
/// `None` when the recipient has no registered relationship: nothing is assumed, so no card is drafted.
pub(crate) fn birthday_card_prompt(relationship: Option<&str>) -> Option<String> {
    let rel = relationship.map(|r| r.trim().to_lowercase()).filter(|r| !r.is_empty())?;
    Some(format!(
        "Write a warm, personal 4-sentence birthday card message from someone to their {rel}. Heartfelt, no clichés about age. Use 'dear' as the only name placeholder. No preamble."
    ))
}

impl super::ConversationEngine {
    /// FestivalOps: compile the festival node's unmet criteria into packets. Returns titles built.
    pub async fn emissary_festival(&self, node: &serde_json::Value) -> Vec<String> {
        let node_id = node
            .get("id")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let title = node
            .get("title")
            .and_then(|x| x.as_str())
            .unwrap_or("the festival")
            .to_string();
        let when = node.get("when_ms").and_then(|x| x.as_i64()).unwrap_or(0);
        let unmet = |c: &str| {
            node.get("readiness")
                .and_then(|r| r.get(c))
                .and_then(|v| v.as_bool())
                != Some(true)
        };
        if !Self::treasury_try_draw("emissary") {
            return vec![];
        }
        let today = local_now();
        let date_str = chrono::DateTime::from_timestamp_millis(when)
            .map(|t| {
                t.with_timezone(today.offset())
                    .format("%A, %B %-d")
                    .to_string()
            })
            .unwrap_or_default();
        let expiry = when + 86_400_000;
        let evidence: Vec<String> = self
            .memory
            .beliefs_matching(
                &title,
                &mind_types::AccessContext::operator(mind_types::Purpose::serving_primary(
                    mind_types::Activity::Proactive,
                )),
            )
            .await
            .unwrap_or_default()
            .iter()
            .take(5)
            .map(|b| format!("{} ({:.2})", b.statement, b.confidence))
            .collect();
        let mut built: Vec<String> = Vec::new();
        let cfg = GenerationConfig {
            max_tokens: 500,
            ..GenerationConfig::default()
        };

        // ---- supplies: PUBLIC lane, generic by construction ----
        if unmet("supplies") {
            let who = "A family";
            let prompt = format!(
                "{who} will attend a local {title} celebration on {date_str}. \
                 Write a practical READINESS CHECKLIST (8-12 short lines, grouped: bring / prepare at home / on the day). \
                 Concrete items only (prasad/offerings, water, cash for donation, comfortable footwear, phone charged for photos, etc). No preamble."
            );
            if let Ok(r) = self
                .inference
                .chat_scoped(
                    vec![ChatMessage::user(&prompt)],
                    cfg.clone(),
                    mind_inference::PrivacyScope::Public,
                )
                .await
            {
                let id = self
                    .packet_add(
                        &node_id,
                        Some("supplies"),
                        "checklist",
                        &format!("{title} — readiness checklist"),
                        r.text.trim(),
                        "festival within 9 days; supplies criterion unmet",
                        evidence.clone(),
                        0.8,
                        false,
                        expiry,
                    )
                    .await;
                let _ = id;
                built.push("supplies checklist".into());
            }
        }

        // ---- logistics + weather + fallback: deterministic forecast, HOUSEHOLD-lane fuse ----
        if unmet("logistics+weather") {
            let mut fc_line = String::from("(forecast unavailable)");
            if let Some(w) = &self.weather {
                let city = self.home_place().await.unwrap_or_default();
                if city.is_empty() {
                    // Home place unknown: no forecast rather than a guessed town.
                } else if let Ok(days) = w.daily_outlook(&city, 16).await {
                    let fdate = chrono::DateTime::from_timestamp_millis(when)
                        .map(|t| {
                            t.with_timezone(today.offset())
                                .format("%Y-%m-%d")
                                .to_string()
                        })
                        .unwrap_or_default();
                    if let Some(d) = days.iter().find(|d| d.date == fdate) {
                        fc_line = format!(
                            "{} {}: {}, {:.0}-{:.0}°F, {:.0}% rain, wind {:.0} mph, sunset {}",
                            d.weekday,
                            d.date,
                            d.desc,
                            d.lo_f,
                            d.hi_f,
                            d.precip_prob,
                            d.wind_mph,
                            d.sunset
                        );
                    }
                }
            }
            let prompt = format!(
                "Event: {title} on {date_str} (local community association event).\nForecast: {fc_line}\n\n\
                 Write a short LOGISTICS PLAN: when to leave, what the weather means for the plan, \
                 and ONE concrete fallback if weather or crowd turns bad. 5-7 lines, no preamble."
            );
            if let Ok(r) = self
                .inference
                .chat_scoped(
                    vec![ChatMessage::user(&prompt)],
                    cfg.clone(),
                    mind_inference::PrivacyScope::Private,
                )
                .await
            {
                self.packet_add(
                    &node_id,
                    Some("logistics+weather"),
                    "plan",
                    &format!("{title} — logistics, weather & fallback"),
                    &format!("FORECAST: {fc_line}\n\n{}", r.text.trim()),
                    "festival within 9 days; logistics criterion unmet",
                    evidence.clone(),
                    0.8,
                    false,
                    expiry,
                )
                .await;
                built.push("logistics+weather plan".into());
            }
        }

        // ---- story + family message: SCAFFOLD/FILL (public prompt, local names) ----
        if unmet("story+message") {
            let child_clause = if self.household_note().await.is_some() {
                " that a child in the family can follow"
            } else {
                " for a general audience"
            };
            let has_partner = {
                let mut rows = self.load_people().await;
                rows.extend(self.load_people_profiles().await);
                registered_by_rels(&rows, PARTNER_RELS).is_some()
            };
            let prompt = festival_prompt(&title, &date_str, child_clause, has_partner);
            if let Ok(r) = self
                .inference
                .chat_scoped(
                    vec![ChatMessage::user(&prompt)],
                    cfg,
                    mind_inference::PrivacyScope::Public,
                )
                .await
            {
                // deterministic FILL: swap the placeholder for the registered partner's name, locally.
                let mut rows = self.load_people().await;
                rows.extend(self.load_people_profiles().await);
                let filled = match registered_by_rels(&rows, PARTNER_RELS) {
                    Some(partner) => r.text.trim().replace("dear", &partner).replace("Dear", &partner),
                    None => r.text.trim().to_string(),
                };
                self.packet_add(
                    &node_id,
                    Some("story+message"),
                    "draft",
                    &format!("{title} — story{}", if has_partner { " + greeting" } else { "" }),
                    &format!("{filled}\n\n(Composed on the public lane with no names; names filled locally — nothing family-identifying left this house.)"),
                    "festival within 9 days; story+message criterion unmet",
                    evidence,
                    0.8,
                    false,
                    expiry,
                )
                .await;
                built.push("story + family message".into());
            }
        }
        built
    }

    /// BirthdayOps: gift/card/plan/collision-check packets for a birthday node (<=14d out).
    pub async fn emissary_birthday(&self, node: &serde_json::Value) -> Vec<String> {
        let node_id = node
            .get("id")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let title = node
            .get("title")
            .and_then(|x| x.as_str())
            .unwrap_or("the birthday")
            .to_string();
        let when = node.get("when_ms").and_then(|x| x.as_i64()).unwrap_or(0);
        let who = title
            .split('\u{2019}')
            .next()
            .unwrap_or(&title)
            .split('\'')
            .next()
            .unwrap_or(&title)
            .trim()
            .to_string();
        let unmet = |c: &str| {
            node.get("readiness")
                .and_then(|r| r.get(c))
                .and_then(|v| v.as_bool())
                != Some(true)
        };
        if !Self::treasury_try_draw("emissary") {
            return vec![];
        }
        let today = local_now();
        let date_str = chrono::DateTime::from_timestamp_millis(when)
            .map(|t| {
                t.with_timezone(today.offset())
                    .format("%A, %B %-d")
                    .to_string()
            })
            .unwrap_or_default();
        let expiry = when + 86_400_000;
        let evidence: Vec<String> = self
            .memory
            .beliefs_matching(
                &format!("{who} birthday gift"),
                &mind_types::AccessContext::operator(mind_types::Purpose::serving_primary(
                    mind_types::Activity::Proactive,
                )),
            )
            .await
            .unwrap_or_default()
            .iter()
            .take(6)
            .map(|b| format!("{} ({:.2})", b.statement, b.confidence))
            .collect();
        let mut built: Vec<String> = Vec::new();
        let cfg = GenerationConfig {
            max_tokens: 500,
            ..GenerationConfig::default()
        };

        // collision-check FIRST — deterministic, and its finding feeds the plan prompt.
        let mut collision_note = String::new();
        if unmet("collision-check") {
            let siblings = self.future_scan(21).await;
            let mut hits: Vec<String> = Vec::new();
            for sib in &siblings {
                let sid = sib.get("id").and_then(|x| x.as_str()).unwrap_or("");
                if sid == node_id {
                    continue;
                }
                let skind = sib.get("kind").and_then(|x| x.as_str()).unwrap_or("");
                if !matches!(skind, "trip" | "festival" | "event") {
                    continue;
                }
                let swhen = sib.get("when_ms").and_then(|x| x.as_i64()).unwrap_or(0);
                let gap_days = (swhen - when) / 86_400_000;
                if gap_days.abs() <= 3 {
                    let stitle = sib.get("title").and_then(|x| x.as_str()).unwrap_or("?");
                    hits.push(format!(
                        "[{skind}] {stitle} — {}",
                        if gap_days == 0 {
                            "SAME DAY".to_string()
                        } else if gap_days > 0 {
                            format!("{gap_days} day(s) AFTER")
                        } else {
                            format!("{} day(s) BEFORE", -gap_days)
                        }
                    ));
                }
            }
            let body = if hits.is_empty() {
                format!("Checked every known event within ±3 days of {who}'s birthday ({date_str}): no collisions. The day is clear.")
            } else {
                collision_note = format!(
                    "CONSTRAINT: adjacent events — {}. Front-load anything heavy (gift, card, errands); avoid plans that create packing or travel stress.",
                    hits.join("; ")
                );
                format!(
                    "⚠️ {who}'s birthday ({date_str}) collides with:\n{}\n\nGuidance: front-load the gift and card BEFORE the birthday; pick a low-logistics celebration; don't schedule anything that competes with packing or departure prep.",
                    hits.iter().map(|h| format!("  • {h}")).collect::<Vec<_>>().join("\n")
                )
            };
            // OBSERVED + PREPARED: the trigger is a family-layer date (user-entered) arriving on
            // the calendar; the scan result IS the finished work. This class of packet may earn a
            // calibrated knock — which is the entire point of preparing it ahead of the day.
            let pid = self
                .packet_add_observed(
                    &node_id,
                    Some("collision-check"),
                    "info",
                    &format!("{who}'s birthday — collision check"),
                    &body,
                    "deterministic cross-event scan (±3 days)",
                    vec![format!("date {date_str} from the family layer (told)")],
                    0.95,
                    false,
                    expiry,
                )
                .await;
            self.packet_mark_prepared(&pid, true).await;
            built.push("collision-check".into());
        }

        if unmet("gift") {
            let facts = if evidence.is_empty() {
                "(no stored gift facts)".to_string()
            } else {
                evidence.join("\n")
            };
            let prompt = format!(
                "Facts about a birthday gift decision (from stored, dated notes):\n{facts}\n\nBirthday: {date_str}. {collision_note}\n\n\
                 Write a GIFT STATUS packet: what's already decided, what still needs an action (order dates, budget), and ONE concrete recommendation for what to do in the next 48h. Use ONLY the facts above — never invent products, prices, or preferences. 6-9 lines, no preamble."
            );
            if let Ok(r) = self
                .inference
                .chat_scoped(
                    vec![ChatMessage::user(&prompt)],
                    cfg.clone(),
                    mind_inference::PrivacyScope::Private,
                )
                .await
            {
                let mut ev = evidence.clone();
                ev.push(format!("date {date_str} from the family layer (told)"));
                let pid = self
                    .packet_add_observed(
                        &node_id,
                        Some("gift"),
                        "plan",
                        &format!("{who}'s birthday — gift status & next action"),
                        r.text.trim(),
                        "birthday within 14 days; gift criterion unmet",
                        ev,
                        0.8,
                        false,
                        expiry,
                    )
                    .await;
                // Prepared only when the model produced substance, not an apology-shaped stub.
                self.packet_mark_prepared(&pid, r.text.trim().len() > 80)
                    .await;
                built.push("gift".into());
            }
        }

        if unmet("card") {
            // Addressed by the recipient's REGISTERED relationship; none registered -> no card is assumed.
            let mut rows = self.load_people().await;
            rows.extend(self.load_people_profiles().await);
            let who_l = who.to_lowercase();
            let rel = rows
                .iter()
                .find(|p| {
                    p.get("name")
                        .and_then(|x| x.as_str())
                        .is_some_and(|n| n.trim().to_lowercase() == who_l)
                })
                .and_then(|p| p.get("relationship").and_then(|x| x.as_str()).map(String::from));
            if let Some(prompt) = birthday_card_prompt(rel.as_deref()) {
                if let Ok(r) = self
                    .inference
                    .chat_scoped(
                        vec![ChatMessage::user(&prompt)],
                        cfg.clone(),
                        mind_inference::PrivacyScope::Public,
                    )
                    .await
                {
                    let filled = r.text.trim().replace("dear", &who).replace("Dear", &who);
                    let pid = self.packet_add_observed(&node_id, Some("card"), "draft", &format!("{who}'s birthday — card draft"), &format!("{filled}\n\n(Composed on the public lane with no names; name filled locally.)"), "birthday within 14 days; card criterion unmet", vec![format!("date {date_str} from the family layer (told)")], 0.75, false, expiry).await;
                    self.packet_mark_prepared(&pid, filled.len() > 60).await;
                    built.push("card".into());
                }
            }
        }

        if unmet("plan") {
            let mut fc = String::new();
            if let Some(w) = &self.weather {
                let city = self.home_place().await.unwrap_or_default();
                if city.is_empty() {
                    // Home place unknown: no forecast rather than a guessed town.
                } else if let Ok(days) = w.daily_outlook(&city, 16).await {
                    let fdate = chrono::DateTime::from_timestamp_millis(when)
                        .map(|t| {
                            t.with_timezone(today.offset())
                                .format("%Y-%m-%d")
                                .to_string()
                        })
                        .unwrap_or_default();
                    if let Some(d) = days.iter().find(|d| d.date == fdate) {
                        fc = format!(
                            "Forecast that day: {}, {:.0}-{:.0}°F, {:.0}% rain.",
                            d.desc, d.lo_f, d.hi_f, d.precip_prob
                        );
                    }
                }
            }
            let household_line = match self.household_note().await {
                Some(h) => format!("Household: {h}."),
                None => "Household: unknown — keep options adaptable.".to_string(),
            };
            let prompt = format!(
                "Plan a birthday celebration for {who}. Date: {date_str}. {fc} {collision_note}\n\
                 {household_line}\n\
                 Give TWO options — one quiet/at-home, one out-but-low-logistics — each 3 lines (what, prep needed, why it fits the constraints). No preamble."
            );
            if let Ok(r) = self
                .inference
                .chat_scoped(
                    vec![ChatMessage::user(&prompt)],
                    cfg,
                    mind_inference::PrivacyScope::Private,
                )
                .await
            {
                let pid = self
                    .packet_add_observed(
                        &node_id,
                        Some("plan"),
                        "plan",
                        &format!("{who}'s birthday — two celebration options"),
                        r.text.trim(),
                        "birthday within 14 days; plan criterion unmet",
                        vec![format!("date {date_str} from the family layer (told)")],
                        0.75,
                        false,
                        expiry,
                    )
                    .await;
                self.packet_mark_prepared(&pid, r.text.trim().len() > 80)
                    .await;
                built.push("plan".into());
            }
        }
        built
    }

    /// TripOps: packing/documents/weather+fallback/route+timing packets for a trip node (<=10d).
    pub async fn emissary_trip(&self, node: &serde_json::Value) -> Vec<String> {
        let node_id = node
            .get("id")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let title = node
            .get("title")
            .and_then(|x| x.as_str())
            .unwrap_or("the trip")
            .to_string();
        let when = node.get("when_ms").and_then(|x| x.as_i64()).unwrap_or(0);
        let end = node.get("end_ms").and_then(|x| x.as_i64()).unwrap_or(when);
        let unmet = |c: &str| {
            node.get("readiness")
                .and_then(|r| r.get(c))
                .and_then(|v| v.as_bool())
                != Some(true)
        };
        if !Self::treasury_try_draw("emissary") {
            return vec![];
        }
        let today = local_now();
        let date_str = chrono::DateTime::from_timestamp_millis(when)
            .map(|t| {
                t.with_timezone(today.offset())
                    .format("%A, %B %-d")
                    .to_string()
            })
            .unwrap_or_default();
        let nights = ((end - when) / 86_400_000).max(1);
        // Destination heuristic: first capitalized word of the title, else home.
        let dest = title
            .split_whitespace()
            .find(|w| w.chars().next().map(|c| c.is_uppercase()).unwrap_or(false))
            .unwrap_or("home")
            .to_string();
        let expiry = end + 86_400_000;
        let evidence: Vec<String> = self
            .memory
            .beliefs_matching(
                &title,
                &mind_types::AccessContext::operator(mind_types::Purpose::serving_primary(
                    mind_types::Activity::Proactive,
                )),
            )
            .await
            .unwrap_or_default()
            .iter()
            .take(6)
            .map(|b| format!("{} ({:.2})", b.statement, b.confidence))
            .collect();
        let mut built: Vec<String> = Vec::new();
        let cfg = GenerationConfig {
            max_tokens: 550,
            ..GenerationConfig::default()
        };

        // weather across the trip window — deterministic, feeds packing + fallback.
        let mut fc_lines: Vec<String> = Vec::new();
        if let Some(w) = &self.weather {
            if let Ok(days) = w.daily_outlook(&dest, 16).await {
                let d0 = chrono::DateTime::from_timestamp_millis(when)
                    .map(|t| t.with_timezone(today.offset()).date_naive());
                let d1 = chrono::DateTime::from_timestamp_millis(end)
                    .map(|t| t.with_timezone(today.offset()).date_naive());
                if let (Some(d0), Some(d1)) = (d0, d1) {
                    for d in &days {
                        if let Ok(nd) = chrono::NaiveDate::parse_from_str(&d.date, "%Y-%m-%d") {
                            if nd >= d0 && nd <= d1 {
                                fc_lines.push(format!(
                                    "{} {}: {}, {:.0}-{:.0}°F, {:.0}% rain",
                                    d.weekday, d.date, d.desc, d.lo_f, d.hi_f, d.precip_prob
                                ));
                            }
                        }
                    }
                }
            }
        }
        let fc_block = if fc_lines.is_empty() {
            "(forecast unavailable)".to_string()
        } else {
            fc_lines.join("\n")
        };

        if unmet("packing") {
            let household_line = match self.household_note().await {
                Some(h) => format!("Travelling party: {h}."),
                None => "Travelling party: unknown — group the list generically.".to_string(),
            };
            let prompt = format!(
                "Packing list for a {nights}-night trip to {dest} starting {date_str}. {household_line}\n\
                 Forecast:\n{fc_block}\n\nGroup: adults / child / shared (chargers, meds, documents, snacks-for-the-drive). Weather-appropriate. 14-20 lines total, no preamble."
            );
            if let Ok(r) = self
                .inference
                .chat_scoped(
                    vec![ChatMessage::user(&prompt)],
                    cfg.clone(),
                    mind_inference::PrivacyScope::Private,
                )
                .await
            {
                self.packet_add(
                    &node_id,
                    Some("packing"),
                    "checklist",
                    &format!("{dest} trip — packing list"),
                    r.text.trim(),
                    "trip within 10 days; packing criterion unmet",
                    evidence.clone(),
                    0.8,
                    false,
                    expiry,
                )
                .await;
                built.push("packing".into());
            }
        }

        if unmet("documents") {
            let facts = if evidence.is_empty() {
                "(no stored booking facts)".to_string()
            } else {
                evidence.join("\n")
            };
            let body = format!(
                "DOCUMENTS & CONFIRMATIONS — everything the substrate holds:\n{facts}\n\n\
                 Standard set: IDs, insurance cards, booking confirmation (screenshot it offline), payment cards, any tickets.\n\
                 One check to run the night before: confirmation email accessible offline + hotel phone number saved."
            );
            self.packet_add(
                &node_id,
                Some("documents"),
                "checklist",
                &format!("{dest} trip — documents & confirmations"),
                &body,
                "deterministic composition from stored booking facts",
                evidence.clone(),
                0.9,
                false,
                expiry,
            )
            .await;
            built.push("documents".into());
        }

        if unmet("weather+fallback") {
            let party_clause = match self.household_note().await {
                Some(h) => format!(" suitable for this party ({h})"),
                None => String::new(),
            };
            let prompt = format!(
                "A trip to {dest}, {nights} nights from {date_str}. Forecast:\n{fc_block}\n\n\
                 Write: (1) what the weather means for the trip in one line per day; (2) TWO indoor fallback activities in {dest}{party_clause}, if rain hits. 8-10 lines, no preamble."
            );
            if let Ok(r) = self
                .inference
                .chat_scoped(
                    vec![ChatMessage::user(&prompt)],
                    cfg.clone(),
                    mind_inference::PrivacyScope::Private,
                )
                .await
            {
                self.packet_add(
                    &node_id,
                    Some("weather+fallback"),
                    "plan",
                    &format!("{dest} trip — weather & fallbacks"),
                    &format!("FORECAST:\n{fc_block}\n\n{}", r.text.trim()),
                    "trip within 10 days; weather criterion unmet",
                    vec![],
                    0.8,
                    false,
                    expiry,
                )
                .await;
                built.push("weather+fallback".into());
            }
        }

        if unmet("route+timing") {
            let origin = self
                .home_place()
                .await
                .unwrap_or_else(|| "the traveller's home (place not set)".to_string());
            let party_clause = match self.household_note().await {
                Some(h) => format!(" with {h}"),
                None => String::new(),
            };
            let facts = if evidence.is_empty() {
                String::new()
            } else {
                format!("Known constraints:\n{}\n", evidence.join("\n"))
            };
            let prompt = format!(
                "Drive plan: {origin} to {dest}, car trip{party_clause}, arriving {date_str}.\n{facts}\
                 Write: departure window recommendation, drive time estimate, ONE good rest stop pattern, and arrival-day sequencing around any known appointment. 6-8 lines, no preamble."
            );
            if let Ok(r) = self
                .inference
                .chat_scoped(
                    vec![ChatMessage::user(&prompt)],
                    cfg,
                    mind_inference::PrivacyScope::Private,
                )
                .await
            {
                self.packet_add(
                    &node_id,
                    Some("route+timing"),
                    "plan",
                    &format!("{dest} trip — route & timing"),
                    r.text.trim(),
                    "trip within 10 days; route criterion unmet",
                    evidence,
                    0.75,
                    false,
                    expiry,
                )
                .await;
                built.push("route+timing".into());
            }
        }
        built
    }

    /// `ym board` — what am I carrying? The pull-side operations view (the charter's cockpit).
    pub async fn ops_board(&self) -> String {
        let mut out = String::from("🗂 OPERATIONS BOARD\n");
        let live = self.live_packets().await;
        let needs_word = live
            .iter()
            .filter(|p| {
                p.get("confirmation_required")
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false)
                    && p.get("status").and_then(|x| x.as_str()) == Some("proposed")
            })
            .count();
        out.push_str(&format!(
            "Packets: {} live ({} awaiting your word — `packets`)\n",
            live.len(),
            needs_word
        ));
        let ranked = self.future_fragile(14).await;
        if let Some((score, n)) = ranked.first() {
            out.push_str(&format!(
                "Most fragile: {} (fragility {score:.1})\n",
                n.get("title").and_then(|x| x.as_str()).unwrap_or("?")
            ));
        }
        if let Some(rep) = self
            .memory
            .profile_get("nightshift_report")
            .await
            .ok()
            .flatten()
        {
            out.push_str(&format!("Last shift: {}\n", rep.replace('\n', " · ")));
        }
        out.push_str(&format!(
            "\n{}\n",
            Self::treasury_report()
                .lines()
                .take(7)
                .collect::<Vec<_>>()
                .join("\n")
        ));
        // Self-accountability lines: calibration + immunology. The board is
        // where the family SEES that the mind measures itself.
        out.push_str(&format!("\n{}\n", self.judgment_report().await));
        // The north-star DIRECTION, not just today's score — surfaced where it is seen daily.
        out.push_str(&format!("{}\n", self.judgment_trend_report().await));
        out.push_str(&format!("{}\n", Self::immune_board_line()));
        out.push_str("\nDetail: `packets` · `future` · `regrets` · `providers` · `nightshift` · `immune` · `judgment`");
        out
    }
}


impl super::ConversationEngine {
    /// The person's home place: their `home_place` setting, `YM_WEATHER_PLACE`, or the modal
    /// city of their own photo archive. `None` when none of those exist -- never a guessed town.
    pub(crate) async fn home_place(&self) -> Option<String> {
        if let Some(v) = self.memory.profile_get("home_place").await.ok().flatten() {
            if !v.trim().is_empty() {
                return Some(v.trim().to_string());
            }
        }
        if let Ok(v) = std::env::var("YM_WEATHER_PLACE") {
            if !v.trim().is_empty() {
                return Some(v.trim().to_string());
            }
        }
        self.home_city_now().await
    }

    /// The person's own name: the `name` setting, else `YM_USER_NAME`. `None` when unknown.
    pub(crate) async fn person_name(&self) -> Option<String> {
        let from_profile = self
            .memory
            .profile_get("name")
            .await
            .ok()
            .flatten()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        from_profile.or_else(|| {
            std::env::var("YM_USER_NAME")
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        })
    }

    /// A one-line description of who travels / celebrates with the person, supplied by them
    /// (the `household` setting, e.g. "two adults and a child"). `None` when not set.
    pub(crate) async fn household_note(&self) -> Option<String> {
        self.memory
            .profile_get("household")
            .await
            .ok()
            .flatten()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    }
}

#[cfg(test)]
mod household_neutral_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn no_registered_partner_means_no_partner_greeting() {
        let rows = vec![json!({"name":"Sam","relationship":"friend"})];
        assert!(registered_by_rels(&rows, PARTNER_RELS).is_none());
        let p = festival_prompt("Diwali", "Sunday, Nov 8", " for a general audience", false).to_lowercase();
        for w in ["husband", "wife", "spouse", "partner", "message:", "dear"] {
            assert!(!p.contains(w), "prompt assumed a partner: {w}");
        }
    }

    #[test]
    fn registered_partner_is_neutral_and_found_by_any_partner_word() {
        for rel in ["wife", "Husband", "spouse", "partner"] {
            let rows = vec![json!({"name":"Alex","relationship":rel})];
            assert_eq!(registered_by_rels(&rows, PARTNER_RELS).as_deref(), Some("Alex"));
        }
        let p = festival_prompt("Diwali", "d", "", true).to_lowercase();
        assert!(p.contains("their partner") && !p.contains("husband") && !p.contains("wife"));
    }

    #[test]
    fn card_needs_a_registered_relationship_and_is_neutral() {
        assert!(birthday_card_prompt(None).is_none());
        assert!(birthday_card_prompt(Some("  ")).is_none());
        let p = birthday_card_prompt(Some("Sister")).unwrap();
        assert!(p.contains("their sister") && !p.contains("husband") && !p.contains("wife"));
    }
}
