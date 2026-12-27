// SPDX-License-Identifier: Apache-2.0

//! Phase 8-7-2 Stage B GUI verification (`#[cfg(feature = "gui-test")]` ONLY).
//!
//! Every conflict here is raised through the production path: the document is
//! opened with `open_path_in_new_tab` (which registers the real
//! `ExternalFileWatcher`), the file is changed on the local APFS disk, and
//! `check_external` (the window-activation re-check) records the banner. The
//! conflict actions then run unchanged. The earlier A-3/A-4 harnesses passed a
//! freshly captured fingerprint to `record_external_conflict_banner`
//! directly, which is why the stale-baseline defect was not caught.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gpui::{AsyncWindowContext, Context, WeakEntity, Window};
use momiji_core::BytePos;
use momiji_storage::{Encoding, ExternalChangeKind, FileFingerprint};

use super::Shell;
use super::a6_harness::wait_for;
use crate::settings::Language;
use crate::{CommandArgs, CommandId, ViewId};

fn text_of(s: &Shell, cx: &Context<Shell>, view: ViewId) -> Option<String> {
    let snap = s.editor.read(cx).app.snapshot(view).ok()?;
    snap.text(BytePos(0)..BytePos(snap.byte_len())).ok()
}

fn dirty(s: &Shell, cx: &Context<Shell>, view: ViewId) -> Option<bool> {
    s.editor
        .read(cx)
        .app
        .view_state(view)
        .ok()
        .map(|st| st.dirty)
}

fn sha(bytes: &[u8]) -> [u8; 32] {
    momiji_storage::sha256::sha256_bytes(bytes)
}

fn sjis(text: &str) -> Vec<u8> {
    momiji_storage::encode(text, Encoding::ShiftJis, false, None).unwrap_or_default()
}

fn has_japanese(text: &str) -> bool {
    text.chars().any(|c| ('\u{3000}'..='\u{9fff}').contains(&c))
}

/// Opens `path` through the production open path and waits until the tab is
/// active and its external watcher is registered.
async fn open(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    path: &Path,
) -> Option<ViewId> {
    let p = path.to_path_buf();
    weak.update_in(cx, |s, w, cx| s.open_path_in_new_tab(p, None, None, w, cx))
        .ok()?;
    wait_for(weak, cx, |s, _, cx| {
        let view = s.editor.read(cx).view;
        let at = s.editor.read(cx).app.document_path(view).ok().flatten()?;
        (at == path && s.phase7.external_watchers.contains_key(&view)).then_some(view)
    })
    .await
}

fn activate(s: &mut Shell, view: ViewId, w: &mut Window, cx: &mut Context<Shell>) -> bool {
    let Some(index) = s.tabs.iter().position(|t| t.view == view) else {
        return false;
    };
    s.activate_tab(index, w, cx);
    s.editor.read(cx).view == view
}

/// Raises a conflict for `view` exactly as window activation does and waits
/// for the newly recorded banner. Since Phase 10-1-R1 a change that is already shown keeps its
/// banner and its number, so a banner of this view that is bound to exactly what is on the disk
/// now (compared with a fresh capture) also counts. (A new number counts as before, whatever it is
/// bound to: a banner put back to an older state must make the scene fail, not be passed over.)
async fn raise(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    view: ViewId,
) -> Option<(u64, ExternalChangeKind, Option<FileFingerprint>)> {
    let before = weak
        .update_in(cx, |s, w, cx| {
            if !activate(s, view, w, cx) {
                return None;
            }
            let prev = s.phase7.external_conflict.as_ref().map(|c| c.conflict_id);
            s.check_external(w, cx);
            Some(prev)
        })
        .ok()??;
    wait_for(weak, cx, |s, _, _| {
        let c = s.phase7.external_conflict.as_ref()?;
        let bound_to_the_disk = || {
            let limit = momiji_storage::DEFAULT_HASH_THRESHOLD_BYTES;
            c.disk_fingerprint.is_some()
                && FileFingerprint::capture(&c.path, limit).ok() == c.disk_fingerprint
        };
        (c.view == view && (Some(c.conflict_id) != before || bound_to_the_disk()))
            .then(|| (c.conflict_id, c.kind, c.disk_fingerprint.clone()))
    })
    .await
}

/// Verifies, after a successful reload/overwrite, that the watcher of `view`
/// holds a baseline equal to a fresh capture of the disk (review cycle 2:
/// direct evidence instead of only "no banner appeared"), then re-runs the
/// activation check and requires that no banner at all is recorded
/// (Phase 8-7-2 review LOW-2 / cycle 2 MEDIUM-1, LOW-1).
async fn no_spurious_conflict(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    view: ViewId,
) -> bool {
    // Wait (bounded) until the watcher baseline equals the current disk state;
    // the background adopt path may still be running.
    let baseline_matches = wait_for(weak, cx, |s, _, _| {
        let watcher = s.phase7.external_watchers.get(&view)?.clone();
        let w = watcher.try_lock().ok()?;
        let disk = FileFingerprint::capture(w.path(), momiji_storage::DEFAULT_HASH_THRESHOLD_BYTES)
            .ok()?;
        (w.baseline() == Some(&disk)).then_some(())
    })
    .await
    .is_some();
    if !baseline_matches {
        return false;
    }
    let Some(before) = weak
        .update_in(cx, |s, w, cx| {
            if !activate(s, view, w, cx) {
                return None;
            }
            let prev = s.phase7.external_conflict.as_ref().map(|c| c.conflict_id);
            s.check_external(w, cx);
            Some(prev)
        })
        .ok()
        .flatten()
    else {
        return false;
    };
    quiet(weak, cx, 600).await;
    weak.update_in(cx, |s, _, _| {
        s.phase7
            .external_conflict
            .as_ref()
            .is_none_or(|c| Some(c.conflict_id) == before)
    })
    .unwrap_or(false)
}

/// Runs `step` repeatedly (diff-load polling included) until it yields.
async fn settle<T>(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    mut probe: impl FnMut(&mut Shell, &mut Window, &mut Context<Shell>) -> Option<T>,
) -> Option<T> {
    wait_for(weak, cx, |s, w, cx| {
        let _ = s.poll_all_diff_tabs(w, cx);
        probe(s, w, cx)
    })
    .await
}

/// Lets in-flight background work finish (used where nothing may change).
async fn quiet(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext, ms: u64) {
    let until = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < until {
        let _ = weak.update_in(cx, |s, w, cx| {
            let _ = s.poll_all_diff_tabs(w, cx);
        });
        cx.background_executor()
            .timer(Duration::from_millis(16))
            .await;
    }
}

fn edit(s: &mut Shell, cx: &mut Context<Shell>, view: ViewId, marker: &str) {
    s.editor.update(cx, |ed, _| {
        let _ = ed.app.dispatch(
            view,
            CommandId::ReplaceSelection,
            CommandArgs::Text(marker.to_owned()),
        );
    });
}

fn idle_save(s: &Shell, cx: &Context<Shell>, view: ViewId) -> bool {
    s.editor
        .read(cx)
        .app
        .view_state(view)
        .is_ok_and(|st| !matches!(st.save, crate::SaveStatus::InProgress))
}

struct Report {
    lines: Vec<String>,
    pass: bool,
    state_path: PathBuf,
    started: Instant,
}

impl Report {
    fn check(&mut self, id: &str, ok: bool, detail: String) {
        self.pass &= ok;
        self.lines.push(format!(
            "P8_7_2_{id}={} {detail} at_ms={}",
            if ok { "PASS" } else { "FAIL" },
            self.started.elapsed().as_millis()
        ));
        // Partial progress, so a run that times out still shows each result.
        let partial = self.state_path.with_file_name("fixture.partial");
        let _ = std::fs::write(partial, self.lines.join("\n"));
    }
}

pub(super) fn run(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    cx.spawn_in(window, async move |weak, cx| {
        let root = state_path
            .parent()
            .expect("validated fixture path")
            .join("p872");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::create_dir_all(&root);
        let mut r = Report {
            lines: Vec::new(),
            pass: true,
            state_path: state_path.clone(),
            started: Instant::now(),
        };
        // Phase 8-10-1: these checks are about the banner of an unmodified document, which is
        // what the user gets with "follow external changes" switched off.
        let _ = weak.update_in(cx, |s, _, _| {
            s.language = Language::Japanese;
            s.external.set_auto_reload(false);
        });

        // ---- B01 + B03: unedited document, external change, discard & reload.
        let a = root.join("b01-clean.txt");
        let _ = std::fs::write(&a, "A1 元の内容\n");
        let va = open(&weak, cx, &a).await;
        let _ = std::fs::write(&a, "A2 外部で変更した内容（長さも違う）\n");
        let raised = match va {
            Some(v) => raise(&weak, cx, v).await,
            None => None,
        };
        let disk = std::fs::read(&a).unwrap_or_default();
        let bound_now = raised
            .as_ref()
            .and_then(|(_, _, fp)| fp.as_ref())
            .is_some_and(|fp| fp.sha256 == Some(sha(&disk)));
        r.check(
            "B01_CLEAN_DETECT",
            raised.is_some() && bound_now,
            format!(
                "kind={:?} fingerprint_bound_to_current_disk={bound_now}",
                raised.as_ref().map(|x| x.1)
            ),
        );
        if let (Some(v), Some((cid, _, _))) = (va, raised.clone()) {
            let _ = weak.update_in(cx, |s, w, cx| s.conflict_action_discard_and_reload(cid, w, cx));
            let expect = String::from_utf8_lossy(&disk).into_owned();
            let ok = settle(&weak, cx, |s, _, cx| {
                (text_of(s, cx, v).as_deref() == Some(expect.as_str())
                    && s.phase7.external_conflict.is_none())
                .then_some(())
            })
            .await
            .is_some();
            let (notice, is_dirty) = weak
                .update_in(cx, |s, _, cx| {
                    (
                        s.notice.as_ref().map(|n| n.to_string()).unwrap_or_default(),
                        dirty(s, cx, v),
                    )
                })
                .unwrap_or_default();
            r.check(
                "B03_DISCARD_RELOAD",
                ok && is_dirty == Some(false) && std::fs::read(&a).ok() == Some(disk.clone()),
                format!("reloaded={ok} dirty={is_dirty:?} notice_ja={}", has_japanese(&notice)),
            );
            let silent = no_spurious_conflict(&weak, cx, v).await;
            r.check(
                "B03B_NO_SPURIOUS_AFTER_RELOAD",
                silent,
                format!("recheck_after_reload_silent={silent}"),
            );
        } else {
            r.check("B03_DISCARD_RELOAD", false, "no conflict raised".into());
            r.check("B03B_NO_SPURIOUS_AFTER_RELOAD", false, "no conflict raised".into());
        }

        // ---- B02 + B04: edited document, external change, cancel the reload.
        let b = root.join("b02-dirty.txt");
        let _ = std::fs::write(&b, "B1\n");
        let vb = open(&weak, cx, &b).await;
        if let Some(v) = vb {
            let _ = weak.update_in(cx, |s, _, cx| edit(s, cx, v, "LOCAL_B_"));
        }
        let _ = std::fs::write(&b, "B2 external\n");
        let raised_b = match vb {
            Some(v) => raise(&weak, cx, v).await,
            None => None,
        };
        let disk_b = std::fs::read(&b).unwrap_or_default();
        let bound_b = raised_b
            .as_ref()
            .and_then(|(_, _, fp)| fp.as_ref())
            .is_some_and(|fp| fp.sha256 == Some(sha(&disk_b)));
        r.check(
            "B02_DIRTY_DETECT",
            raised_b.is_some() && bound_b,
            format!("fingerprint_bound_to_current_disk={bound_b}"),
        );
        if let (Some(v), Some((cid, _, _))) = (vb, raised_b.clone()) {
            let before = weak
                .update_in(cx, |s, _, cx| text_of(s, cx, v))
                .ok()
                .flatten();
            let _ = weak.update_in(cx, |s, _, cx| s.conflict_action_cancel(cid, cx));
            quiet(&weak, cx, 300).await;
            let (after, conflict, d) = weak
                .update_in(cx, |s, _, cx| {
                    (
                        text_of(s, cx, v),
                        s.phase7.external_conflict.is_some(),
                        dirty(s, cx, v),
                    )
                })
                .unwrap_or_default();
            r.check(
                "B04_RELOAD_CANCEL",
                after == before
                    && after.as_deref().is_some_and(|t| t.contains("LOCAL_B_"))
                    && !conflict
                    && d == Some(true)
                    && std::fs::read(&b).ok() == Some(disk_b.clone()),
                format!("edit_kept={} disk_unchanged=true", after == before),
            );
        } else {
            r.check("B04_RELOAD_CANCEL", false, "no conflict raised".into());
        }

        // ---- B05: explicit overwrite approval of the edited document.
        let raised_b2 = match vb {
            Some(v) => raise(&weak, cx, v).await,
            None => None,
        };
        if let (Some(v), Some((cid, _, _))) = (vb, raised_b2) {
            let _ = weak.update_in(cx, |s, w, cx| s.conflict_action_confirm_overwrite(cid, w, cx));
            let ok = settle(&weak, cx, |s, _, cx| {
                let disk = std::fs::read_to_string(&b).unwrap_or_default();
                (disk.contains("LOCAL_B_") && idle_save(s, cx, v) && dirty(s, cx, v) == Some(false))
                    .then_some(())
            })
            .await
            .is_some();
            r.check(
                "B05_OVERWRITE_APPROVED",
                ok,
                format!("disk_has_local_edit={ok}"),
            );
            let silent = no_spurious_conflict(&weak, cx, v).await;
            r.check(
                "B05C_NO_SPURIOUS_AFTER_OVERWRITE",
                silent,
                format!("recheck_after_overwrite_silent={silent}"),
            );
        } else {
            r.check("B05_OVERWRITE_APPROVED", false, "no conflict raised".into());
            r.check("B05C_NO_SPURIOUS_AFTER_OVERWRITE", false, "no conflict raised".into());
        }

        // ---- B06: overwrite cancelled (keep edits) leaves the disk alone.
        let c = root.join("b06.txt");
        let _ = std::fs::write(&c, "C1\n");
        let vc = open(&weak, cx, &c).await;
        if let Some(v) = vc {
            let _ = weak.update_in(cx, |s, _, cx| edit(s, cx, v, "LOCAL_C_"));
        }
        let _ = std::fs::write(&c, "C2 external\n");
        let raised_c = match vc {
            Some(v) => raise(&weak, cx, v).await,
            None => None,
        };
        if let (Some(v), Some((cid, _, _))) = (vc, raised_c) {
            let _ = weak.update_in(cx, |s, _, cx| s.conflict_action_keep_edits(cid, cx));
            // A stale approval of the dismissed conflict must be refused.
            let _ = weak.update_in(cx, |s, w, cx| s.conflict_action_confirm_overwrite(cid, w, cx));
            quiet(&weak, cx, 400).await;
            let t = weak
                .update_in(cx, |s, _, cx| text_of(s, cx, v))
                .ok()
                .flatten()
                .unwrap_or_default();
            let disk = std::fs::read_to_string(&c).unwrap_or_default();
            r.check(
                "B06_OVERWRITE_CANCEL",
                disk == "C2 external\n" && t.contains("LOCAL_C_"),
                format!("disk_unchanged={} edit_kept={}", disk == "C2 external\n", t.contains("LOCAL_C_")),
            );
        } else {
            r.check("B06_OVERWRITE_CANCEL", false, "no conflict raised".into());
        }

        // ---- B07: the disk changes again after detection, before approval.
        let _ = super::external_sync::reload_trace::take();
        let raised_c2 = match vc {
            Some(v) => raise(&weak, cx, v).await,
            None => None,
        };
        if let (Some(v), Some((cid, _, _))) = (vc, raised_c2) {
            let _ = std::fs::write(&c, "C3 changed again before approval\n");
            let _ = weak.update_in(cx, |s, w, cx| s.conflict_action_discard_and_reload(cid, w, cx));
            quiet(&weak, cx, 600).await;
            let t1 = weak
                .update_in(cx, |s, _, cx| text_of(s, cx, v))
                .ok()
                .flatten()
                .unwrap_or_default();
            let _ = weak.update_in(cx, |s, w, cx| s.conflict_action_confirm_overwrite(cid, w, cx));
            quiet(&weak, cx, 600).await;
            let disk_after = std::fs::read_to_string(&c).unwrap_or_default();
            let t2 = weak
                .update_in(cx, |s, _, cx| text_of(s, cx, v))
                .ok()
                .flatten()
                .unwrap_or_default();
            // A fresh detection binds the new disk state and then succeeds.
            super::external_sync::reload_trace::note("---- C3 is on the disk".into());
            let raised_c3 = raise(&weak, cx, v).await;
            let fresh_ok = if let Some((cid3, _, _)) = raised_c3 {
                let _ = weak.update_in(cx, |s, w, cx| s.conflict_action_discard_and_reload(cid3, w, cx));
                settle(&weak, cx, |s, _, cx| {
                    (text_of(s, cx, v).as_deref() == Some("C3 changed again before approval\n"))
                        .then_some(())
                })
                .await
                .is_some()
            } else {
                false
            };
            r.check(
                "B07_RECHANGE_BEFORE_APPROVAL",
                t1.contains("LOCAL_C_")
                    && t2.contains("LOCAL_C_")
                    && disk_after == "C3 changed again before approval\n"
                    && fresh_ok,
                format!(
                    "reload_refused={} overwrite_refused={} fresh_reload_ok={fresh_ok}",
                    t1.contains("LOCAL_C_"),
                    disk_after == "C3 changed again before approval\n"
                ),
            );
        } else {
            r.check("B07_RECHANGE_BEFORE_APPROVAL", false, "no conflict raised".into());
        }

        for line in super::external_sync::reload_trace::take() {
            r.lines.push(format!("P8_7_2_B07_TRACE {line}"));
        }

        // ---- B05b: approved overwrite after an earlier discard & reload (UTF-8).
        let mut b05b = String::from("no document");
        let mut b05b_ok = false;
        if let Some(v) = vc {
            let _ = weak.update_in(cx, |s, _, cx| edit(s, cx, v, "LOCAL_C2_"));
            let _ = std::fs::write(&c, "C4 external after reload\n");
            if let Some((cid, _, _)) = raise(&weak, cx, v).await {
                let _ = weak.update_in(cx, |s, w, cx| s.conflict_action_confirm_overwrite(cid, w, cx));
                b05b_ok = settle(&weak, cx, |s, _, cx| {
                    (std::fs::read_to_string(&c).unwrap_or_default().contains("LOCAL_C2_")
                        && idle_save(s, cx, v))
                    .then_some(())
                })
                .await
                .is_some();
                let notice = weak
                    .update_in(cx, |s, _, _| s.notice.as_ref().map(|n| n.to_string()))
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                b05b = format!("overwritten={b05b_ok} notice={notice:?}");
            } else {
                b05b = "no conflict raised".into();
            }
        }
        r.check("B05B_OVERWRITE_AFTER_RELOAD", b05b_ok, b05b);

        // ---- B08: the disk changes after approval, before the worker runs.
        let d = root.join("b08.txt");
        let _ = std::fs::write(&d, "D1\n");
        let vd = open(&weak, cx, &d).await;
        if let Some(v) = vd {
            let _ = weak.update_in(cx, |s, _, cx| edit(s, cx, v, "LOCAL_D_"));
        }
        let _ = std::fs::write(&d, "D2 external\n");
        let raised_d = match vd {
            Some(v) => raise(&weak, cx, v).await,
            None => None,
        };
        let raised_d_ok = raised_d.is_some();
        let mut reload_kept = false;
        let mut overwrite_kept = false;
        if let (Some(v), Some((cid, _, _))) = (vd, raised_d) {
            let _ = weak.update_in(cx, |s, w, cx| {
                s.conflict_action_discard_and_reload(cid, w, cx);
                let _ = std::fs::write(&d, "D3 written right after approval\n");
            });
            quiet(&weak, cx, 600).await;
            reload_kept = weak
                .update_in(cx, |s, _, cx| text_of(s, cx, v))
                .ok()
                .flatten()
                .is_some_and(|t| t.contains("LOCAL_D_"));
            if let Some((cid2, _, _)) = raise(&weak, cx, v).await {
                let _ = weak.update_in(cx, |s, w, cx| {
                    s.conflict_action_confirm_overwrite(cid2, w, cx);
                    let _ = std::fs::write(&d, "D4 written right after overwrite approval\n");
                });
                let _ = settle(&weak, cx, |s, _, cx| idle_save(s, cx, v).then_some(())).await;
                quiet(&weak, cx, 400).await;
                let disk = std::fs::read_to_string(&d).unwrap_or_default();
                let t = weak
                    .update_in(cx, |s, _, cx| text_of(s, cx, v))
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                // Review LOW-1: an aborted overwrite leaves the buffer dirty; a
                // successful save followed by the D4 write would leave it clean.
                let still_dirty = weak
                    .update_in(cx, |s, _, cx| dirty(s, cx, v))
                    .ok()
                    .flatten()
                    == Some(true);
                overwrite_kept = disk == "D4 written right after overwrite approval\n"
                    && t.contains("LOCAL_D_")
                    && still_dirty;
            }
        }
        r.check(
            "B08_RECHANGE_AFTER_APPROVAL",
            raised_d_ok && reload_kept && overwrite_kept,
            format!("reload_aborted_edit_kept={reload_kept} overwrite_aborted_third_party_kept={overwrite_kept}"),
        );

        // ---- B09: external deletion.
        let e = root.join("b09.txt");
        let _ = std::fs::write(&e, "E1\n");
        let ve = open(&weak, cx, &e).await;
        if let Some(v) = ve {
            let _ = weak.update_in(cx, |s, _, cx| edit(s, cx, v, "LOCAL_E_"));
        }
        let _ = std::fs::remove_file(&e);
        let raised_e = match ve {
            Some(v) => raise(&weak, cx, v).await,
            None => None,
        };
        if let (Some(v), Some((cid, kind, fp))) = (ve, raised_e) {
            let _ = weak.update_in(cx, |s, w, cx| s.conflict_action_discard_and_reload(cid, w, cx));
            let _ = weak.update_in(cx, |s, w, cx| s.conflict_action_confirm_overwrite(cid, w, cx));
            quiet(&weak, cx, 500).await;
            let t = weak
                .update_in(cx, |s, _, cx| text_of(s, cx, v))
                .ok()
                .flatten()
                .unwrap_or_default();
            r.check(
                "B09_DELETED",
                kind == ExternalChangeKind::Deleted
                    && fp.is_none()
                    && t.contains("LOCAL_E_")
                    && !e.exists(),
                format!("kind={kind:?} edit_kept={} not_recreated={}", t.contains("LOCAL_E_"), !e.exists()),
            );
        } else {
            r.check("B09_DELETED", false, "no conflict raised".into());
        }

        // ---- B10: atomic replacement by another file.
        let f = root.join("b10.txt");
        let _ = std::fs::write(&f, "F1\n");
        let vf = open(&weak, cx, &f).await;
        if let Some(v) = vf {
            let _ = weak.update_in(cx, |s, _, cx| edit(s, cx, v, "LOCAL_F_"));
        }
        let staged = root.join("b10.staged");
        let _ = std::fs::write(&staged, "F2 replaced atomically\n");
        let staged_ino = super::test_os::file_number(&staged);
        let _ = std::fs::rename(&staged, &f);
        let raised_f = match vf {
            Some(v) => raise(&weak, cx, v).await,
            None => None,
        };
        if let (Some(v), Some((cid, kind, fp))) = (vf, raised_f) {
            let _ = weak.update_in(cx, |s, w, cx| s.conflict_action_discard_and_reload(cid, w, cx));
            let ok = settle(&weak, cx, |s, _, cx| {
                (text_of(s, cx, v).as_deref() == Some("F2 replaced atomically\n")).then_some(())
            })
            .await
            .is_some();
            r.check(
                "B10_REPLACED",
                kind == ExternalChangeKind::ReplacedAtomically
                    && fp.as_ref().map(|x| x.ino) == staged_ino
                    && ok,
                format!("kind={kind:?} bound_to_new_object={} reloaded={ok}", fp.as_ref().map(|x| x.ino) == staged_ino),
            );
        } else {
            r.check("B10_REPLACED", false, "no conflict raised".into());
        }

        // ---- B11: the action applies to the conflict's document, not the active tab.
        let g = root.join("b11-target.txt");
        let h = root.join("b11-other.txt");
        let _ = std::fs::write(&g, "G1\n");
        let _ = std::fs::write(&h, "H1\n");
        let vg = open(&weak, cx, &g).await;
        let vh = open(&weak, cx, &h).await;
        if let (Some(vg), Some(vh)) = (vg, vh) {
            let _ = weak.update_in(cx, |s, _, cx| {
                edit(s, cx, vg, "LOCAL_G_");
                edit(s, cx, vh, "LOCAL_H_");
            });
            let _ = std::fs::write(&g, "G2 external\n");
            if let Some((cid, _, _)) = raise(&weak, cx, vg).await {
                let _ = weak.update_in(cx, |s, w, cx| {
                    let _ = activate(s, vh, w, cx);
                    s.conflict_action_discard_and_reload(cid, w, cx);
                });
                let ok = settle(&weak, cx, |s, _, cx| {
                    (text_of(s, cx, vg).as_deref() == Some("G2 external\n")).then_some(())
                })
                .await
                .is_some();
                let other = weak
                    .update_in(cx, |s, _, cx| text_of(s, cx, vh))
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                r.check(
                    "B11_TAB_TARGET",
                    ok && other.contains("LOCAL_H_")
                        && std::fs::read_to_string(&h).ok().as_deref() == Some("H1\n"),
                    format!("target_reloaded={ok} other_tab_untouched={}", other.contains("LOCAL_H_")),
                );
            } else {
                r.check("B11_TAB_TARGET", false, "no conflict raised".into());
            }
        } else {
            r.check("B11_TAB_TARGET", false, "open failed".into());
        }

        // ---- B12: Save As while in conflict writes the local edit elsewhere.
        let k = root.join("b12.txt");
        let k_out = root.join("b12-saved-as.txt");
        let _ = std::fs::write(&k, "K1\n");
        let vk = open(&weak, cx, &k).await;
        if let Some(v) = vk {
            let _ = weak.update_in(cx, |s, _, cx| edit(s, cx, v, "LOCAL_K_"));
        }
        let _ = std::fs::write(&k, "K2 external\n");
        let raised_k = match vk {
            Some(v) => raise(&weak, cx, v).await,
            None => None,
        };
        if let Some((cid, _, _)) = raised_k {
            let out = k_out.clone();
            let _ = weak.update_in(cx, |s, w, cx| s.conflict_action_save_as(cid, Some(out), w, cx));
            let ok = settle(&weak, cx, |_, _, _| {
                std::fs::read_to_string(&k_out)
                    .ok()
                    .filter(|t| t.contains("LOCAL_K_"))
            })
            .await
            .is_some();
            r.check(
                "B12_SAVE_AS_IN_CONFLICT",
                ok && std::fs::read_to_string(&k).ok().as_deref() == Some("K2 external\n"),
                format!("saved_as={ok} original_disk_unchanged=true"),
            );
        } else {
            r.check("B12_SAVE_AS_IN_CONFLICT", false, "no conflict raised".into());
        }

        // ---- B13: Shift_JIS + CRLF reload and approved overwrite keep the format.
        let sj1 = sjis(&"日本語のテキスト文書です。改行は CRLF。\r\n二行目もシフトJIS。\r\n".repeat(20));
        let sj2 = sjis(&"外部で書き換えたシフトJISの内容です。\r\n三行目。\r\n".repeat(20));
        let m = root.join("b13-sjis.txt");
        let _ = std::fs::write(&m, &sj1);
        let vm = open(&weak, cx, &m).await;
        let mut b13 = String::new();
        let mut b13_ok = false;
        if let Some(v) = vm {
            let info = weak
                .update_in(cx, |s, _, cx| s.editor.read(cx).app.file_info(v).ok())
                .ok()
                .flatten();
            // Phase 8-8-2: Shift_JIS text that reads the same as CP932 opens editable in
            // the preferred one of the two (default CP932), so either is a correct open;
            // the check below requires that exact encoding to survive reload and overwrite.
            let opened_enc = info.as_ref().map(|i| i.encoding);
            let opened_sjis = matches!(opened_enc, Some(Encoding::ShiftJis | Encoding::Cp932));
            let _ = std::fs::write(&m, &sj2);
            if let Some((cid, _, _)) = raise(&weak, cx, v).await {
                let _ = weak.update_in(cx, |s, w, cx| s.conflict_action_discard_and_reload(cid, w, cx));
                let reloaded = settle(&weak, cx, |s, _, cx| {
                    text_of(s, cx, v)
                        .filter(|t| t.contains("外部で書き換えた"))
                        .map(|_| ())
                })
                .await
                .is_some();
                let _ = weak.update_in(cx, |s, _, cx| edit(s, cx, v, "ローカル編集"));
                let sj3 = sjis(&"三度目の外部変更です。\r\n".repeat(20));
                let _ = std::fs::write(&m, &sj3);
                let mut seen: Vec<String> = Vec::new();
                let mut fp_matches_disk = false;
                let overwrote = if let Some((cid2, _, fp2)) = raise(&weak, cx, v).await {
                    fp_matches_disk = fp2.as_ref().is_some_and(|f| {
                        FileFingerprint::capture(&m, u64::MAX).ok().as_ref() == Some(f)
                    });
                    let _ =
                        weak.update_in(cx, |s, w, cx| s.conflict_action_confirm_overwrite(cid2, w, cx));
                    settle(&weak, cx, |s, _, cx| {
                        if let Some(n) = s.notice.as_ref().map(|n| n.to_string())
                            && seen.last() != Some(&n)
                        {
                            seen.push(n);
                        }
                        let bytes = std::fs::read(&m).unwrap_or_default();
                        let text = momiji_storage::DecodedText::decode(bytes, Some(Encoding::ShiftJis))
                            .text()
                            .into_owned();
                        (text.contains("ローカル編集")
                            && text.contains("\r\n")
                            && !text.replace("\r\n", "").contains('\n')
                            && idle_save(s, cx, v))
                        .then_some(())
                    })
                    .await
                    .is_some()
                } else {
                    false
                };
                let info2 = weak
                    .update_in(cx, |s, _, cx| s.editor.read(cx).app.file_info(v).ok())
                    .ok()
                    .flatten();
                let still_sjis = opened_sjis && info2.as_ref().map(|i| i.encoding) == opened_enc;
                b13_ok = opened_sjis && reloaded && overwrote && still_sjis;
                let notice = weak
                    .update_in(cx, |s, _, _| s.notice.as_ref().map(|n| n.to_string()))
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                let head: String = momiji_storage::DecodedText::decode(
                    std::fs::read(&m).unwrap_or_default(),
                    Some(Encoding::ShiftJis),
                )
                .text()
                .chars()
                .take(40)
                .collect();
                b13 = format!(
                    "opened_sjis={opened_sjis} opened_enc={opened_enc:?} reloaded={reloaded} overwrite_sjis_crlf={overwrote} encoding_kept={still_sjis} notice={notice:?} disk_head={head:?} approved_fp_matches_disk={fp_matches_disk} notices={seen:?}"
                );
            } else {
                b13 = "no conflict raised".into();
            }
        }
        r.check("B13_SJIS_CRLF", b13_ok, b13);

        // ---- B14: large documents. The reload runs under the 64 MiB
        // comparison-load budget (A-4-R1 design). Each size must either reload
        // or fail closed with the edit kept and a notice; the boundary is
        // recorded as a known limitation, not asserted.
        let mut b14_ok = true;
        let mut b14_rows = Vec::new();
        for mib in [4usize, 8, 16, 40] {
            let big = root.join(format!("b14-large-{mib}.txt"));
            let row = "大容量文書の行です abcdefghijklmnopqrstuvwxyz 0123456789\n";
            let mut body = row.repeat((mib * 1024 * 1024) / row.len());
            // Odd byte length: an even-length UTF-8 file also decodes as
            // UTF-16 and opens read-only awaiting an encoding choice (existing
            // detection behaviour, recorded in the Stage C audit).
            if body.len().is_multiple_of(2) {
                body.push('x');
            }
            let _ = std::fs::write(&big, &body);
            let Some(v) = open(&weak, cx, &big).await else {
                b14_ok = false;
                b14_rows.push(format!("{mib}MiB=open_failed"));
                continue;
            };
            let (edited, edit_diag) = weak
                .update_in(cx, |s, _, cx| {
                    let res = s.editor.update(cx, |ed, _| {
                        ed.app
                            .dispatch(
                                v,
                                CommandId::ReplaceSelection,
                                CommandArgs::Text("LOCAL_BIG_".to_owned()),
                            )
                            .map(|_| ())
                    });
                    let st = s.editor.read(cx).app.view_state(v).ok();
                    (
                        (
                            text_of(s, cx, v).is_some_and(|t| t.contains("LOCAL_BIG_")),
                            dirty(s, cx, v) == Some(true),
                        ),
                        format!(
                            "dispatch={:?} read_only={:?}",
                            res.err().map(|e| e.to_string()),
                            st.map(|x| x.read_only)
                        ),
                    )
                })
                .unwrap_or_default();
            let body2 = body.replacen("大容量", "外部変更", 1);
            let _ = std::fs::write(&big, &body2);
            let t0 = Instant::now();
            let Some((cid, _, fp)) = raise(&weak, cx, v).await else {
                b14_ok = false;
                b14_rows.push(format!("{mib}MiB=no_conflict"));
                continue;
            };
            let detect_ms = t0.elapsed().as_millis();
            let bound = fp.as_ref().is_some_and(|f| f.sha256 == Some(sha(body2.as_bytes())));
            let t1 = Instant::now();
            let _ = weak.update_in(cx, |s, w, cx| s.conflict_action_discard_and_reload(cid, w, cx));
            let outcome = settle(&weak, cx, |s, _, cx| {
                let notice = s.notice.as_ref().map(|n| n.to_string()).unwrap_or_default();
                let t = text_of(s, cx, v)?;
                if t.starts_with("外部変更文書の行です") {
                    Some((true, false, notice))
                } else if notice.contains("再読み込みに失敗") || notice.contains("開始できません") {
                    Some((false, t.contains("LOCAL_BIG_"), notice))
                } else {
                    None
                }
            })
            .await;
            let action_ms = t1.elapsed().as_millis();
            let state = weak
                .update_in(cx, |s, _, cx| {
                    format!(
                        "head={:?} conflict={} pending_loads={} notice_now={:?}",
                        text_of(s, cx, v).map(|t| t.chars().take(12).collect::<String>()),
                        s.phase7.external_conflict.is_some(),
                        s.pending_diff_loads.len(),
                        s.notice.as_ref().map(|n| n.to_string())
                    )
                })
                .unwrap_or_default();
            let (reloaded, kept, notice) = outcome.clone().unwrap_or((false, false, String::new()));
            let safe = edited.0 && edited.1 && bound && outcome.is_some() && (reloaded || kept);
            b14_ok &= safe;
            b14_rows.push(format!(
                "{mib}MiB=[edited={} {edit_diag} bound={bound} reloaded={reloaded} edit_kept_on_refusal={kept} detect_ms={detect_ms} action_ms={action_ms} notice={notice:?} {state}]",
                edited.0 && edited.1
            ));
        }
        r.check("B14_LARGE", b14_ok, b14_rows.join(" "));

        // ---- B15: a failing reload or overwrite keeps the edit.
        let sub = root.join("b15");
        let _ = std::fs::create_dir_all(&sub);
        let n = sub.join("b15.txt");
        let _ = std::fs::write(&n, "N1\n");
        let vn = open(&weak, cx, &n).await;
        let mut b15_ok = false;
        let mut b15 = String::from("open failed");
        if let Some(v) = vn {
            let _ = weak.update_in(cx, |s, _, cx| edit(s, cx, v, "LOCAL_N_"));
            let _ = std::fs::write(&n, "N2 external\n");
            if let Some((cid, _, _)) = raise(&weak, cx, v).await {
                // The disk content cannot be read: the reload fails.
                super::test_os::set_mode(&n, 0o000);
                let _ = weak.update_in(cx, |s, w, cx| s.conflict_action_discard_and_reload(cid, w, cx));
                quiet(&weak, cx, 800).await;
                super::test_os::set_mode(&n, 0o600);
                let t1 = weak
                    .update_in(cx, |s, _, cx| text_of(s, cx, v))
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                // The directory is read-only: the approved overwrite fails.
                let overwrite_kept = if let Some((cid2, _, _)) = raise(&weak, cx, v).await {
                    super::test_os::set_mode(&sub, 0o500);
                    let _ =
                        weak.update_in(cx, |s, w, cx| s.conflict_action_confirm_overwrite(cid2, w, cx));
                    let _ = settle(&weak, cx, |s, _, cx| idle_save(s, cx, v).then_some(())).await;
                    quiet(&weak, cx, 400).await;
                    super::test_os::set_mode(&sub, 0o700);
                    let t2 = weak
                        .update_in(cx, |s, _, cx| (text_of(s, cx, v), dirty(s, cx, v)))
                        .unwrap_or_default();
                    t2.0.is_some_and(|t| t.contains("LOCAL_N_"))
                        && t2.1 == Some(true)
                        && std::fs::read_to_string(&n).ok().as_deref() == Some("N2 external\n")
                } else {
                    false
                };
                b15_ok = t1.contains("LOCAL_N_") && overwrite_kept;
                b15 = format!(
                    "reload_failure_edit_kept={} overwrite_failure_edit_and_disk_kept={overwrite_kept}",
                    t1.contains("LOCAL_N_")
                );
            } else {
                b15 = "no conflict raised".into();
            }
        }
        super::test_os::set_mode(&sub, 0o700);
        r.check("B15_FAILURE_KEEPS_EDIT", b15_ok, b15);

        // ---- B16: English UI for the same flow (Japanese checked in B03).
        let _ = weak.update_in(cx, |s, _, _| s.language = Language::English);
        let q = root.join("b16.txt");
        let _ = std::fs::write(&q, "Q1\n");
        let vq = open(&weak, cx, &q).await;
        let mut b16_ok = false;
        let mut b16 = String::from("open failed");
        if let Some(v) = vq {
            let _ = std::fs::write(&q, "Q2 external\n");
            if let Some((cid, _, _)) = raise(&weak, cx, v).await {
                let detect_notice = weak
                    .update_in(cx, |s, _, _| s.notice.as_ref().map(|n| n.to_string()))
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                let _ = weak.update_in(cx, |s, w, cx| s.conflict_action_discard_and_reload(cid, w, cx));
                let ok = settle(&weak, cx, |s, _, cx| {
                    (text_of(s, cx, v).as_deref() == Some("Q2 external\n")).then_some(())
                })
                .await
                .is_some();
                let notice = weak
                    .update_in(cx, |s, _, _| s.notice.as_ref().map(|n| n.to_string()))
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                b16_ok = ok
                    && !detect_notice.is_empty()
                    && !has_japanese(&detect_notice)
                    && !notice.is_empty()
                    && !has_japanese(&notice);
                b16 = format!("reloaded={ok} detect_notice_en={detect_notice:?} reload_notice_en={notice:?}");
            } else {
                b16 = "no conflict raised".into();
            }
        }
        let _ = weak.update_in(cx, |s, _, _| s.language = Language::Japanese);
        r.check("B16_ENGLISH_UI", b16_ok, b16);

        let mut report = r.lines.join("\n");
        report.push_str(&format!(
            "\nP8_7_2_STAGE_B_STATUS={}\n",
            if r.pass { "PASS" } else { "FAIL" }
        ));
        let _ = std::fs::remove_dir_all(&root);
        // Phase 8-8-1 (IA-04): a failed check ends the process with status 1.
        super::harness::finish(&weak, cx, &state_path, &report, r.pass);
    })
    .detach();
}
