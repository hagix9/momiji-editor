// SPDX-License-Identifier: Apache-2.0

//! Test-only runner for reproducible application actions. No paths, OS events,
//! filesystem reads, or users' documents are accepted by this fixture runner.

use momiji_core::{BytePos, Selection};

use crate::{App, CommandArgs, CommandId, CommandResult, Mode, SaveStatus, ViewId};

const FIXTURE_SCHEMA_VERSION: u32 = 1;
const FIXTURE_NAME: &str = "emoji-selection";
const EDITOR: &str = "editor";
const SIDE: &str = "side";

#[derive(Clone, Debug, Eq, PartialEq)]
struct Captured {
    body: String,
    anchor: usize,
    caret: usize,
    selections: usize,
    generation: u64,
    mode: Mode,
    undo: usize,
    redo: usize,
    dirty: bool,
    read_only: bool,
    save: SaveStatus,
}

enum ActionArgs {
    None,
    Text(&'static str),
    Mode(Mode),
}

struct Step {
    target: &'static str,
    command: &'static str,
    args: ActionArgs,
    expected: Captured,
}

#[derive(Debug, Eq, PartialEq)]
enum FixtureFailure {
    UnknownVersion(u32),
    UnknownFixture,
    Setup,
    Command {
        step: usize,
        issue: CommandFailure,
    },
    Mismatch {
        step: usize,
        target: &'static str,
        expected: Box<Captured>,
        actual: Box<Captured>,
    },
}

#[derive(Debug, Eq, PartialEq)]
enum CommandFailure {
    UnknownTarget,
    UnsupportedAction,
    Rejected,
}

struct Runner {
    app: App,
    primary: ViewId,
    secondary: ViewId,
}

impl Runner {
    fn new(version: u32, fixture: &str) -> Result<Self, FixtureFailure> {
        if version != FIXTURE_SCHEMA_VERSION {
            return Err(FixtureFailure::UnknownVersion(version));
        }
        if fixture != FIXTURE_NAME {
            return Err(FixtureFailure::UnknownFixture);
        }
        let mut app = App::new();
        let doc = app
            .create_document("前😀後")
            .map_err(|_| FixtureFailure::Setup)?;
        let primary = app
            .add_view(doc, Mode::Text)
            .map_err(|_| FixtureFailure::Setup)?;
        let secondary = app
            .add_view(doc, Mode::Outline)
            .map_err(|_| FixtureFailure::Setup)?;
        app.focus(primary).map_err(|_| FixtureFailure::Setup)?;
        app.dispatch(
            primary,
            CommandId::SetSelection,
            CommandArgs::Selections(vec![Selection {
                anchor: BytePos(7),
                head: BytePos(3),
            }]),
        )
        .map_err(|_| FixtureFailure::Setup)?;
        Ok(Self {
            app,
            primary,
            secondary,
        })
    }

    fn run(&mut self, steps: &[Step]) -> Result<(), FixtureFailure> {
        for (index, step) in steps.iter().enumerate() {
            let view = match step.target {
                EDITOR => self.primary,
                SIDE => self.secondary,
                _ => {
                    return Err(FixtureFailure::Command {
                        step: index + 1,
                        issue: CommandFailure::UnknownTarget,
                    });
                }
            };
            let command = match CommandId::from_key(step.command) {
                Some(CommandId::Save | CommandId::SaveAs) | None => {
                    return Err(FixtureFailure::Command {
                        step: index + 1,
                        issue: CommandFailure::UnsupportedAction,
                    });
                }
                Some(command) => command,
            };
            let args = match step.args {
                ActionArgs::None => CommandArgs::None,
                ActionArgs::Text(text) => CommandArgs::Text(text.to_owned()),
                ActionArgs::Mode(mode) => CommandArgs::Mode(mode),
            };
            let reject = |_| FixtureFailure::Command {
                step: index + 1,
                issue: CommandFailure::Rejected,
            };
            if !matches!(
                self.app.dispatch(view, command, args).map_err(reject)?,
                CommandResult::Applied
            ) {
                return Err(FixtureFailure::Command {
                    step: index + 1,
                    issue: CommandFailure::UnsupportedAction,
                });
            }

            let state = self.app.view_state(view).map_err(reject)?;
            let snapshot = self.app.snapshot(view).map_err(reject)?;
            let first = state.selections.first().copied().unwrap_or_default();
            let actual = Captured {
                body: snapshot.chunks().collect(),
                anchor: first.anchor.0,
                caret: first.head.0,
                selections: state.selections.len(),
                generation: state.revision.generation(),
                mode: state.mode,
                undo: state.undo_depth,
                redo: state.redo_depth,
                dirty: state.dirty,
                read_only: state.read_only,
                save: state.save,
            };
            if actual != step.expected {
                return Err(FixtureFailure::Mismatch {
                    step: index + 1,
                    target: step.target,
                    expected: Box::new(step.expected.clone()),
                    actual: Box::new(actual),
                });
            }
        }
        Ok(())
    }
}

#[test]
fn scripted_views_share_document_history_and_reset_deterministically() {
    let initial = Captured {
        body: "前😀後".into(),
        anchor: 7,
        caret: 3,
        selections: 1,
        generation: 0,
        mode: Mode::Outline,
        undo: 0,
        redo: 0,
        dirty: false,
        read_only: false,
        save: SaveStatus::Unnamed,
    };
    let edited = Captured {
        body: "前東京後".into(),
        anchor: 9,
        caret: 9,
        generation: 1,
        undo: 1,
        dirty: true,
        ..initial.clone()
    };
    let steps = [
        Step {
            target: SIDE,
            command: "edit.replace_selection",
            args: ActionArgs::Text("東京"),
            expected: edited.clone(),
        },
        Step {
            target: EDITOR,
            command: "view.set_mode",
            args: ActionArgs::Mode(Mode::Markdown),
            expected: Captured {
                mode: Mode::Markdown,
                ..edited.clone()
            },
        },
        Step {
            target: SIDE,
            command: "edit.undo",
            args: ActionArgs::None,
            expected: Captured {
                generation: 2,
                redo: 1,
                ..initial
            },
        },
        Step {
            target: EDITOR,
            command: "edit.redo",
            args: ActionArgs::None,
            expected: Captured {
                generation: 3,
                mode: Mode::Markdown,
                ..edited
            },
        },
    ];
    for _ in 0..2 {
        let mut run = Runner::new(FIXTURE_SCHEMA_VERSION, FIXTURE_NAME).unwrap();
        run.run(&steps).unwrap();
    }
}

#[test]
fn schema_target_action_and_expectations_fail_closed() {
    assert!(matches!(
        Runner::new(2, FIXTURE_NAME),
        Err(FixtureFailure::UnknownVersion(2))
    ));
    assert!(matches!(
        Runner::new(1, "not-a-fixture"),
        Err(FixtureFailure::UnknownFixture)
    ));
    let mut run = Runner::new(FIXTURE_SCHEMA_VERSION, FIXTURE_NAME).unwrap();
    let mut step = Step {
        target: "missing",
        command: "edit.undo",
        args: ActionArgs::None,
        expected: Captured {
            body: String::new(),
            anchor: 0,
            caret: 0,
            selections: 1,
            generation: 0,
            mode: Mode::Text,
            undo: 0,
            redo: 0,
            dirty: false,
            read_only: false,
            save: SaveStatus::Unnamed,
        },
    };
    assert_eq!(
        run.run(std::slice::from_ref(&step)),
        Err(FixtureFailure::Command {
            step: 1,
            issue: CommandFailure::UnknownTarget,
        })
    );
    step.target = EDITOR;
    step.command = "unrecognized";
    assert_eq!(
        run.run(std::slice::from_ref(&step)),
        Err(FixtureFailure::Command {
            step: 1,
            issue: CommandFailure::UnsupportedAction,
        })
    );
    step.command = "edit.undo";
    assert!(matches!(
        run.run(&[step]),
        Err(FixtureFailure::Mismatch { step: 1, .. })
    ));
}
