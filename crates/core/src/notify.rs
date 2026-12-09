//! Which events deserve a Windows notification, and what it says.
//!
//! Blackbox mostly runs unseen in the tray, so a regression or a settings
//! reset would go unnoticed without a message. Only those two events are
//! announced; everything else stays in the app.

use crate::analysis::{AnalysisConfig, Verdict};
use crate::error::Result;
use crate::i18n;
use crate::model::{Category, ChangeEvent};
use crate::monitor::MonitorEvent;
use crate::report;
use crate::service::ServiceEvent;
use crate::store::Store;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub title: String,
    pub body: String,
}

/// Labels may name a Steam account ("file · Name"); notifications leave that out.
fn public(label: &str) -> &str {
    label.split(" · ").next().unwrap_or(label)
}

/// A likely reset, a game set below the monitor's refresh rate or a changed
/// critical setting (refresh rate, resolution, V-Sync, frame limit). A reset
/// often touches only a few settings, so the latter two are announced even
/// when the counts look harmless.
fn reset_notice(c: &ChangeEvent) -> Option<Notice> {
    let raw = c.new_value.as_deref()?;
    if c.category != Category::GameConfig {
        return None;
    }
    let reset = i18n::is_reset_value(raw);
    let alert = i18n::vault_alert(raw);
    if !reset && alert.is_none() {
        return None;
    }
    let shown = i18n::display_change(c);
    let summary = shown.new_value.unwrap_or_default();
    let label = public(&c.label);
    let (game, file) = label.split_once(": ").unwrap_or((label, ""));
    let title = if reset {
        crate::tr!("Möglicher Reset: {game}", "Possible reset: {game}")
    } else if alert.as_ref().is_some_and(|a| a.low_hz.is_some()) {
        crate::tr!("{game} läuft unter der Monitor-Frequenz", "{game} runs below the monitor's refresh rate")
    } else {
        crate::tr!("Anzeige-Einstellungen geändert: {game}", "Display settings changed: {game}")
    };
    Some(Notice {
        title,
        body: crate::tr!(
            "{file} – {summary}. In Blackbox unter Loadout Vault prüfen und bei Bedarf wiederherstellen.",
            "{file} – {summary}. Check it in Blackbox under Loadout Vault and restore it if needed."
        ),
    })
}

fn regression_notice(store: &Store, session_id: i64, game_id: &str, game_name: &str) -> Result<Option<Notice>> {
    let game = report::game_report(store, game_id, game_name, &AnalysisConfig::default())?;
    let Some(r) = game.sessions.iter().find(|r| r.session.id == session_id) else { return Ok(None) };
    let Verdict::Regression { avg_change, low_change, stutter_rise, baseline } = r.verdict else { return Ok(None) };
    let cfg = AnalysisConfig::default();
    let fps_dropped = avg_change <= -cfg.min_avg_drop || low_change <= -cfg.min_low_drop;
    let (metric, pct) = match (stutter_rise, fps_dropped, r.session.metrics) {
        // Only the stutters rose: say so instead of a harmless FPS figure.
        (true, false, Some(m)) => {
            let (now, usual) = (format!("{:.1}", m.stutters_per_min), format!("{:.1}", baseline.stutters_per_min));
            (crate::tr!("Ruckler/min {now} statt", "Stutters/min {now} instead of"), usual)
        }
        _ => {
            let (metric, change) = if avg_change <= low_change {
                (i18n::t("Ø FPS", "Avg. FPS").to_string(), avg_change)
            } else {
                (i18n::t("1%-Low", "1% low").to_string(), low_change)
            };
            (metric, format!("{:.0} %", change * 100.0).replace('-', "−"))
        }
    };
    let cause = match r.suspects.first() {
        Some(s) => {
            let (cat, label) = (s.change.category.label(), public(&s.change.label).to_string());
            crate::tr!("Wahrscheinlichste Ursache: {cat} – {label}.", "Most likely cause: {cat} – {label}.")
        }
        None => i18n::t(
            "Seit der letzten guten Session wurde keine Änderung erfasst.",
            "No change was recorded since the last good session.",
        )
        .to_string(),
    };
    Ok(Some(Notice {
        title: crate::tr!("Leistungseinbruch in {game_name}", "Performance drop in {game_name}"),
        body: crate::tr!(
            "{metric} {pct} gegenüber den letzten Sessions. {cause}",
            "{metric} {pct} compared with recent sessions. {cause}"
        ),
    }))
}
/// Notifications for one batch of service events.
pub fn notices_for(store: &Store, events: &[ServiceEvent]) -> Result<Vec<Notice>> {
    let mut out: Vec<Notice> = Vec::new();
    let mut notified_games: Vec<&str> = Vec::new();
    for e in events {
        match e {
            ServiceEvent::Changes(changes) => {
                for c in changes {
                    // One message per game, even if several of its files changed.
                    let game = public(&c.label).split(": ").next().unwrap_or_default();
                    if notified_games.contains(&game) {
                        continue;
                    }
                    if let Some(n) = reset_notice(c) {
                        notified_games.push(game);
                        out.push(n);
                    }
                }
            }
            ServiceEvent::Session(MonitorEvent::SessionEnded { session_id, game, metrics: Some(_) }) => {
                if let Some(n) = regression_notice(store, *session_id, &game.id, &game.name)? {
                    out.push(n);
                }
            }
            ServiceEvent::Session(_) => {}
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ChangeKind, Fact, Game, SessionMetrics};

    fn game() -> Game {
        Game { id: "steam:1".into(), name: "Testspiel".into(), install_dir: "C:\\x".into(), build_id: "1".into() }
    }

    fn play(store: &Store, start: i64, fps: f64) -> (i64, SessionMetrics) {
        let id = store.start_session("steam:1", "Testspiel", start).unwrap();
        let m = SessionMetrics {
            frames: 10_000,
            avg_fps: fps,
            p1_low_fps: fps * 0.7,
            p01_low_fps: fps * 0.5,
            median_frametime_ms: 1000.0 / fps,
            stutters_per_min: 0.0,
            active_secs: 600.0,
        };
        store.finish_session(id, start + 600, Some(&m), None).unwrap();
        (id, m)
    }

    fn ended(id: i64, m: SessionMetrics) -> ServiceEvent {
        ServiceEvent::Session(MonitorEvent::SessionEnded { session_id: id, game: game(), metrics: Some(m) })
    }

    #[test]
    fn regression_is_announced_with_top_suspect() {
        let mut store = Store::open_in_memory().unwrap();
        store.apply_scan(Category::GpuDriver, &[Fact::new(Category::GpuDriver, "gpu", "RX 7900", "1")], 0).unwrap();
        for i in 1..=4 {
            let (id, m) = play(&store, i * 1000, 100.0);
            // Normal sessions are not announced.
            assert!(notices_for(&store, &[ended(id, m)]).unwrap().is_empty());
        }
        store.apply_scan(Category::GpuDriver, &[Fact::new(Category::GpuDriver, "gpu", "RX 7900", "2")], 4800).unwrap();
        let (id, m) = play(&store, 5000, 60.0);
        let n = notices_for(&store, &[ended(id, m)]).unwrap();
        assert_eq!(n.len(), 1);
        assert_eq!(n[0].title, "Performance drop in Testspiel");
        assert!(n[0].body.starts_with("Avg. FPS −40 %"), "{}", n[0].body);
        assert!(n[0].body.contains("Graphics driver – RX 7900"));
    }

    #[test]
    fn notices_in_english() {
        let store = Store::open_in_memory().unwrap();
        let c = store
            .record_change(
                Category::GameConfig,
                "steam:730",
                "Counter-Strike 2: cs2_video.txt · Secret",
                ChangeKind::Modified,
                None,
                Some(&i18n::vault_changed_code(9, 20, true, true, false)),
                10,
            )
            .unwrap();
        let n = i18n::with_lang(i18n::Lang::En, || notices_for(&store, &[ServiceEvent::Changes(vec![c])])).unwrap();
        assert_eq!(n[0].title, "Possible reset: Counter-Strike 2");
        assert_eq!(
            n[0].body,
            "cs2_video.txt – 9 of 20 settings changed – possible reset after a game update. Check it in Blackbox under Loadout Vault and restore it if needed."
        );
    }

    #[test]
    fn game_below_monitor_refresh_rate_is_announced_without_reset() {
        // The real case: 8 of 33 settings, below the reset threshold, but the
        // game fell back from 480 to 60 Hz.
        let store = Store::open_in_memory().unwrap();
        let code = format!(
            "{}{}",
            i18n::vault_changed_code(8, 33, false, false, false),
            i18n::vault_extra_code(Some((60.0, 480)), &["refreshrate_numerator: 480 → 60".to_string()])
        );
        let c = store
            .record_change(
                Category::GameConfig,
                "steam:730",
                "Counter-Strike 2: cs2_video.txt",
                ChangeKind::Modified,
                None,
                Some(&code),
                10,
            )
            .unwrap();
        let n =
            i18n::with_lang(i18n::Lang::En, || notices_for(&store, &[ServiceEvent::Changes(vec![c.clone()])])).unwrap();
        assert_eq!(n.len(), 1);
        assert_eq!(n[0].title, "Counter-Strike 2 runs below the monitor's refresh rate");
        assert!(n[0].body.contains("game set to 60 Hz, the monitor runs at 480 Hz"), "{}", n[0].body);
        assert!(n[0].body.contains("including: refreshrate_numerator: 480 → 60"), "{}", n[0].body);
        let de = i18n::with_lang(i18n::Lang::De, || notices_for(&store, &[ServiceEvent::Changes(vec![c])])).unwrap();
        assert!(de[0].body.contains("Spiel auf 60 Hz eingestellt, Monitor läuft mit 480 Hz"), "{}", de[0].body);

        // A critical setting alone is announced too; ordinary changes are not.
        let crit = format!(
            "{}{}",
            i18n::vault_changed_code(1, 33, false, false, false),
            i18n::vault_extra_code(None, &["fps_max: 400 → 60".to_string()])
        );
        let c = store
            .record_change(
                Category::GameConfig,
                "steam:730",
                "Counter-Strike 2: cs2_user_convars.vcfg",
                ChangeKind::Modified,
                None,
                Some(&crit),
                11,
            )
            .unwrap();
        let plain = store
            .record_change(
                Category::GameConfig,
                "steam:570",
                "Dota 2: video.txt",
                ChangeKind::Modified,
                None,
                Some(&i18n::vault_changed_code(1, 33, false, false, false)),
                11,
            )
            .unwrap();
        let n =
            i18n::with_lang(i18n::Lang::En, || notices_for(&store, &[ServiceEvent::Changes(vec![c, plain])])).unwrap();
        assert_eq!(n.len(), 1);
        assert_eq!(n[0].title, "Display settings changed: Counter-Strike 2");
    }

    #[test]
    fn sessions_without_metrics_are_silent() {
        let store = Store::open_in_memory().unwrap();
        let e = ServiceEvent::Session(MonitorEvent::SessionEnded { session_id: 1, game: game(), metrics: None });
        assert!(notices_for(&store, &[e]).unwrap().is_empty());
    }

    #[test]
    fn resets_are_announced_once_per_game_without_account_names() {
        let store = Store::open_in_memory().unwrap();
        let change = |label: &str, value: &str| {
            store
                .record_change(Category::GameConfig, "steam:730", label, ChangeKind::Modified, None, Some(value), 10)
                .unwrap()
        };
        let events = [ServiceEvent::Changes(vec![
            change(
                "Counter-Strike 2: cs2_video.txt · Geheim",
                "9 von 20 Einträgen geändert – möglicher Reset nach Spiel-Update",
            ),
            change("Counter-Strike 2: cs2_user_keys.vcfg · Geheim", "12 von 30 Einträgen geändert – möglicher Reset"),
            change("Counter-Strike 2: cs2_user_convars.vcfg", "1 von 30 Einträgen geändert"),
        ])];
        let n = notices_for(&store, &events).unwrap();
        assert_eq!(n.len(), 1);
        assert_eq!(n[0].title, "Possible reset: Counter-Strike 2");
        assert!(n[0].body.starts_with("cs2_video.txt – 9 von 20"));
        assert!(!n[0].body.contains("Geheim"));
    }
}
