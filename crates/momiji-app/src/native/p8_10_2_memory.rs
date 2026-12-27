// SPDX-License-Identifier: Apache-2.0

//! Phase 8-10-2 measurements (`#[cfg(feature = "gui-test")]` ONLY): memory, processor time,
//! speed and typing while sharing is on. The other side is another process (`lan_peer`, started
//! by the script that starts this one), so its memory is not counted here. Both use the loopback
//! interface and synthetic files.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gpui::{AsyncWindowContext, Context, EntityInputHandler, WeakEntity, Window};
use momiji_lan::TransferState;

use super::Shell;
use super::a6_harness::wait_for;
use super::lan_panel::{SaveFolder, TEST_PEERS};
use super::p8_8_7_harness::{char_key, pause, send, view};
use super::p8_10_2_harness::{CODE, lan, last_state, on_panel, set_code, typing};

/// Memory (MiB) and processor time (s) of this process, from `ps` (numbers only).
fn usage() -> (f64, f64) {
    let out = std::process::Command::new("/bin/ps")
        .args(["-o", "rss=,time=", "-p", &std::process::id().to_string()])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let mut fields = out.split_whitespace();
    let rss = fields.next().and_then(|v| v.parse::<f64>().ok());
    let time = fields.next().map(|t| {
        t.split(':').fold(0., |sum, part| {
            sum * 60. + part.parse::<f64>().unwrap_or(0.)
        })
    });
    (rss.map_or(-1., |kib| kib / 1024.), time.unwrap_or(-1.))
}

/// The number of threads of this process (one line each after the heading; only counted).
fn threads() -> usize {
    std::process::Command::new("/bin/ps")
        .args(["-M", "-o", "pid=", "-p", &std::process::id().to_string()])
        .output()
        .map_or(0, |o| o.stdout.iter().filter(|b| **b == b'\n').count())
}

struct Sheet {
    lines: Vec<String>,
    partial: PathBuf,
}

impl Sheet {
    fn add(&mut self, line: String) {
        self.lines.push(format!("P8_10_2_MEASURE_{line}"));
        let _ = std::fs::write(&self.partial, self.lines.join("\n"));
    }

    /// Waits, then notes the memory at the end and the processor share of the wait.
    async fn rest(&mut self, cx: &mut AsyncWindowContext, stage: &str, ms: u64) {
        let (before, began) = (usage().1, Instant::now());
        pause(cx, ms).await;
        let (rss, after) = usage();
        let cpu = (after - before) / began.elapsed().as_secs_f64() * 100.;
        self.add(format!("{stage}: rss={rss:.1} cpu_percent={cpu:.2}"));
    }

    async fn type_in(
        &mut self,
        weak: &WeakEntity<Shell>,
        cx: &mut AsyncWindowContext,
        stage: &str,
    ) {
        let (p95, max, gap) = typing(weak, cx).await;
        let ms = |d: Duration| d.as_secs_f64() * 1000.;
        self.add(format!(
            "{stage}: key_p95_ms={:.2} key_max_ms={:.2} timer_4ms_max_ms={:.2} rss={:.1}",
            ms(p95),
            ms(max),
            ms(gap),
            usage().0
        ));
    }
}

impl Sheet {
    /// Keys into the shared text itself; it goes to the other side meanwhile.
    async fn type_in_field(
        &mut self,
        weak: &WeakEntity<Shell>,
        cx: &mut AsyncWindowContext,
        stage: &str,
    ) {
        let _ = weak.update_in(cx, |s, w, cx| {
            let field = lan(s).read(cx).text.clone();
            field.read(cx).focus.clone().focus(w);
        });
        pause(cx, 100).await;
        let (mut keys, mut gap) = (Vec::new(), Duration::ZERO);
        for _ in 0..300 {
            keys.push(send(weak, cx, char_key("a")).await);
            let tick = Instant::now();
            pause(cx, 4).await;
            gap = gap.max(tick.elapsed());
        }
        keys.sort();
        let ms = |d: Duration| d.as_secs_f64() * 1000.;
        self.add(format!(
            "{stage}: key_p95_ms={:.2} key_max_ms={:.2} timer_4ms_max_ms={:.2} rss={:.1}",
            ms(keys[285]),
            ms(keys[299]),
            ms(gap),
            usage().0
        ));
    }
}

/// Starts saving the named file of the first peer.
async fn save(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext, name: &str) -> Option<()> {
    wait_for(weak, cx, |s, _, cx| {
        let view = lan(s).read(cx).view.clone()?;
        let peer = view.peers.first()?;
        let file = peer.files.iter().find(|f| f.name == name)?.id;
        let id = peer.id;
        on_panel(s, cx, |p, cx| p.save(id, file, cx));
        Some(())
    })
    .await
}

/// Until every transfer has ended; the peak of the memory on the way.
async fn finished(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) -> (bool, f64) {
    let mut peak = 0f64;
    let end = Instant::now() + Duration::from_secs(300);
    while Instant::now() < end {
        peak = peak.max(usage().0);
        let done = weak
            .update_in(cx, |s, _, cx| {
                let view = lan(s).read(cx).view.clone()?;
                view.transfers.iter().all(|t| t.state.finished()).then(|| {
                    view.transfers
                        .iter()
                        .all(|t| matches!(t.state, TransferState::Done(_)))
                })
            })
            .ok()
            .flatten();
        if let Some(good) = done {
            return (good, peak);
        }
        pause(cx, 100).await;
    }
    (false, peak)
}

pub(super) fn run(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    cx.spawn_in(window, async move |weak, cx| {
        let root = state_path
            .parent()
            .expect("the fixture directory")
            .join("p8-10-2");
        let out = root.join("out");
        std::fs::create_dir_all(&out).expect("a test folder");
        let meet = root.join("meet");
        *TEST_PEERS.lock().expect("no panic holds it") = Some(meet);
        let mut sheet = Sheet {
            lines: Vec::new(),
            partial: state_path.with_file_name("fixture.partial"),
        };
        phases(&weak, cx, &root, &out, &mut sheet).await;
        let report = format!("{}\nP8_10_2_MEMORY=DONE\n", sheet.lines.join("\n"));
        super::harness::finish(&weak, cx, &state_path, &report, true);
    })
    .detach();
}

async fn phases(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    root: &Path,
    out: &Path,
    sheet: &mut Sheet,
) {
    sheet.rest(cx, "off, panel never opened", 6000).await;
    let _ = weak.update_in(cx, |s, w, cx| s.toggle_lan_panel(w, cx));
    sheet.rest(cx, "off, panel open", 6000).await;
    let began = Instant::now();
    let _ = weak.update_in(cx, |s, _, cx| {
        set_code(s, cx, CODE);
        on_panel(s, cx, |p, cx| {
            p.folder = SaveFolder::of(out);
            p.start(cx);
        });
    });
    sheet.add(format!(
        "start: gui_ms={:.2}",
        began.elapsed().as_secs_f64() * 1000.
    ));
    // The script starts the other side when it sees this file.
    sheet.rest(cx, "listening, nobody there", 8000).await;
    let _ = std::fs::write(root.join("peer-may-start"), "");
    let met = wait_for(weak, cx, |s, _, cx| {
        (lan(s).read(cx).connected() == 1).then_some(())
    })
    .await;
    sheet.add(format!("connected={}", met.is_some()));
    sheet.rest(cx, "connected, idle", 10_000).await;
    sheet.type_in(weak, cx, "typing, connected").await;

    let text = "共有するテキスト 0123456789\n".repeat((1 << 20) / 36);
    let _ = weak.update_in(cx, |s, w, cx| {
        let field = lan(s).read(cx).text.clone();
        field.update(cx, |ed, cx| ed.replace_text_in_range(None, &text, w, cx));
    });
    // Longest delay of a timer while the panel takes the text and sends it.
    let (mut gap, began) = (Duration::ZERO, Instant::now());
    while began.elapsed() < Duration::from_secs(2) {
        let tick = Instant::now();
        pause(cx, 4).await;
        gap = gap.max(tick.elapsed());
    }
    sheet.add(format!(
        "{} KiB of shared text: timer_4ms_max_ms={:.2}",
        text.len() / 1024,
        gap.as_secs_f64() * 1000.
    ));
    sheet.rest(cx, "text of 1 MiB shared", 3000).await;
    sheet
        .type_in_field(weak, cx, "typing into the shared text of 1 MiB")
        .await;
    let _ = weak.update_in(cx, |s, _, cx| on_panel(s, cx, |p, cx| p.clear_text(cx)));

    let began = Instant::now();
    for i in 0..50 {
        let _ = save(weak, cx, &format!("small-{i}.txt")).await;
    }
    let (good, peak) = finished(weak, cx).await;
    sheet.add(format!(
        "50 small files: done={good} seconds={:.2} peak_rss={peak:.1}",
        began.elapsed().as_secs_f64()
    ));
    for (name, gib) in [("one.bin", 1.), ("four.bin", 4.)] {
        let (cpu, began) = (usage().1, Instant::now());
        let _ = save(weak, cx, name).await;
        let (good, peak) = finished(weak, cx).await;
        let seconds = began.elapsed().as_secs_f64();
        sheet.add(format!(
            "{name} of {gib} GiB: done={good} seconds={seconds:.2} mib_per_s={:.0} peak_rss={peak:.1} cpu_s={:.1}",
            gib * 1024. / seconds,
            usage().1 - cpu
        ));
        let _ = std::fs::remove_file(out.join(name));
    }
    sheet.rest(cx, "after the transfers", 4000).await;

    // Two at once, with a Markdown split view, typing and a composition.
    let md = root.join("shared.md");
    let body = "# 見出し\n\n本文 **太字** と `code` の段落。\n\n- 項目\n- item\n\n".repeat(14_000);
    let _ = std::fs::write(&md, body);
    let path = md.clone();
    let _ = weak.update_in(cx, |s, w, cx| {
        s.open_path_in_new_tab(path, None, None, w, cx)
    });
    let _ = wait_for(weak, cx, |s, _, cx| {
        let v = view(s, cx);
        (s.editor.read(cx).app.document_path(v).ok().flatten()? == md).then_some(())
    })
    .await;
    let _ = cx.update(|w, app| w.dispatch_action(Box::new(super::ModeMarkdownSplit), app));
    sheet
        .rest(cx, "Markdown split of 1 MiB, connected", 5000)
        .await;
    sheet
        .type_in(weak, cx, "typing, Markdown split, connected")
        .await;
    let _ = save(weak, cx, "load-a.bin").await;
    let _ = save(weak, cx, "load-b.bin").await;
    pause(cx, 500).await;
    sheet
        .type_in(weak, cx, "typing, Markdown split, two files arriving")
        .await;
    let mut slowest = Duration::ZERO;
    let mut kept = true;
    for text in ["に", "にほ", "にほん", "にほんご"] {
        for _ in 0..10 {
            let took = weak
                .update_in(cx, |s, w, cx| {
                    s.editor.update(cx, |ed, cx| {
                        let began = Instant::now();
                        ed.replace_and_mark_text_in_range(None, text, None, w, cx);
                        kept &= ed.marked_text_range(w, cx).is_some();
                        began.elapsed()
                    })
                })
                .unwrap_or(Duration::MAX);
            slowest = slowest.max(took);
            pause(cx, 30).await;
            kept &= weak
                .update_in(cx, |s, _, cx| s.any_ime_composing(cx))
                .unwrap_or(false);
        }
    }
    let _ = weak.update_in(cx, |s, w, cx| {
        s.editor
            .update(cx, |ed, cx| ed.replace_text_in_range(None, "日本語", w, cx));
    });
    let running = weak
        .update_in(cx, |s, _, cx| {
            last_state(s, cx) == Some(TransferState::Running)
        })
        .unwrap_or(false);
    sheet.add(format!(
        "composition, two files arriving: kept={kept} still_arriving={running} slowest_ms={:.2}",
        slowest.as_secs_f64() * 1000.
    ));

    let _ = weak.update_in(cx, |s, _, cx| {
        let view = lan(s).read(cx).view.clone().expect("sharing");
        for t in view.transfers.iter().filter(|t| !t.state.finished()) {
            on_panel(s, cx, |p, cx| p.cancel(t.id, cx));
        }
    });
    let began = Instant::now();
    while momiji_lan::test_support::disk_work() > 0 && began.elapsed() < Duration::from_secs(20) {
        pause(cx, 5).await;
    }
    sheet.add(format!(
        "cancel: last disk work ended after ms={:.0}",
        began.elapsed().as_secs_f64() * 1000.
    ));
    sheet.rest(cx, "after the cancel", 4000).await;
    let began = Instant::now();
    let _ = weak.update_in(cx, |s, _, cx| on_panel(s, cx, |p, cx| p.stop(cx)));
    while momiji_lan::active_shares() > 0 && began.elapsed() < Duration::from_secs(20) {
        pause(cx, 5).await;
    }
    sheet.add(format!(
        "stop: everything ended after ms={:.0}",
        began.elapsed().as_secs_f64() * 1000.
    ));
    sheet.rest(cx, "after the stop", 6000).await;
    // Phase 9-5-R1: does the memory kept after a cancel grow with each round?
    for round in 1..=12 {
        let _ = weak.update_in(cx, |s, _, cx| {
            set_code(s, cx, CODE);
            on_panel(s, cx, |p, cx| p.start(cx));
        });
        let begun = save(weak, cx, "load-a.bin").await.is_some()
            && save(weak, cx, "load-b.bin").await.is_some();
        pause(cx, 1000).await;
        let arriving = usage().0;
        let cancels = weak.update_in(cx, |s, _, cx| {
            let view = lan(s).read(cx).view.clone().expect("sharing");
            let mut asked = 0;
            for t in view.transfers.iter().filter(|t| !t.state.finished()) {
                on_panel(s, cx, |p, cx| p.cancel(t.id, cx));
                asked += 1;
            }
            asked
        });
        pause(cx, 700).await;
        let cancelled = usage().0;
        let _ = weak.update_in(cx, |s, _, cx| on_panel(s, cx, |p, cx| p.stop(cx)));
        pause(cx, 700).await;
        sheet.add(format!(
            "round {round}: begun={begun} cancelled={cancels:?} arriving_rss={arriving:.1} cancelled_rss={cancelled:.1} stopped_rss={:.1} disk_work={} shares={} threads={}",
            usage().0,
            momiji_lan::test_support::disk_work(),
            momiji_lan::active_shares(),
            threads()
        ));
    }
    // A stop may still be ending on a busy disk; it has to end in the end.
    let began = Instant::now();
    while (momiji_lan::active_shares() > 0 || momiji_lan::test_support::disk_work() > 0)
        && began.elapsed() < Duration::from_secs(60)
    {
        pause(cx, 20).await;
    }
    sheet.add(format!(
        "after the last stop: ended_after_ms={} disk_work={} shares={} threads={}",
        began.elapsed().as_millis(),
        momiji_lan::test_support::disk_work(),
        momiji_lan::active_shares(),
        threads()
    ));
    sheet.rest(cx, "after 12 rounds", 5000).await;
}
