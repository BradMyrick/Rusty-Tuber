//! Control interface: a dependency-free stdin command reader that drives the
//! avatar by translating simple text commands into [`state::StateCommand`]s.
//!
//! This is the **control seam** for headless operation. It reads lines from
//! stdin; a hotkey daemon or Stream Deck integration can pipe commands here, or
//! — more directly — construct [`StateCommand`]s and feed the same `mpsc`
//! sender the binary uses (see [`crate::run`]). The [`protocol`] types
//! (observe avatar state via the broadcast channel) round out the surface an
//! embedding program would want.
//!
//! ## Commands
//!
//! | command | effect |
//! |---------|--------|
//! | `emotion <name>` | Trigger an eye-expression set; auto-reverts on its timer. |
//! | `clear` | Drop the emotion override; return to the resting face. |
//! | `default <name>` | Change the resting emotion. |
//! | `mouth <closed\|partial\|medium\|open>` | Force a mouth level (ignores mic). |
//! | `mouth auto` | Resume mic-driven mouth. |
//! | `viseme <name>` | Force a viseme shape (viseme mode). |
//! | `viseme auto` | Resume the viseme classifier. |
//! | `reload` | Re-read `config.toml` and rebuild the pipeline. |
//! | `eyes <open\|closed>` | Force eyes (pauses blinking). |
//! | `eyes auto` | Resume blinking. |
//! | `help` / `?` | Show the command list. |
//! | `quit` / `exit` | Shut the process down. |
//!
//! Commands are case-insensitive; blank lines are ignored.

use crate::assets::AssetCatalog;
use crate::protocol::{EyeState, MouthState, Viseme};
use crate::state::StateCommand;
use std::io::BufRead;
use std::sync::{Arc, RwLock};
use tracing::info;

/// Handles to the currently-running pipeline core, installed by the
/// supervisor (`lib.rs`) after a successful build and cleared during teardown.
/// All process-lifetime control frontends (stdin reader, HTTP server, OSC
/// server) route through this, so they survive hot reloads and keep working
/// even while no core is running (e.g. a config that fails to load).
pub struct CoreControl {
    /// Command channel of the live state task.
    pub cmd_tx: tokio::sync::mpsc::UnboundedSender<StateCommand>,
    /// The live core's asset catalog (for emotion-name warnings).
    pub catalog: Arc<AssetCatalog>,
}

/// Shared, swappable slot holding the [`CoreControl`] of the running core
/// (`None` while no core is running — failed build or between reloads).
/// Readers clone the `Arc` out under a short lock; no lock is held across
/// an await.
#[derive(Default)]
pub struct CoreHandles {
    current: RwLock<Option<Arc<CoreControl>>>,
}

impl CoreHandles {
    pub fn new() -> Arc<Self> {
        Arc::new(CoreHandles {
            current: RwLock::new(None),
        })
    }

    /// Install the handles of a freshly built core (replacing any previous).
    pub fn install(&self, ctl: CoreControl) {
        *self.current.write().unwrap() = Some(Arc::new(ctl));
    }

    /// Remove the current core's handles (teardown / failed build).
    pub fn clear(&self) {
        *self.current.write().unwrap() = None;
    }

    /// Snapshot the current core's handles, if a core is running.
    pub fn current(&self) -> Option<Arc<CoreControl>> {
        self.current.read().unwrap().clone()
    }
}

/// Outcome of parsing one input line.
#[derive(Debug, PartialEq)]
enum Parsed {
    /// A recognized control command to forward to the state task.
    Command(StateCommand),
    /// Print the help text.
    Help,
    /// Shut the process down.
    Quit,
    /// A blank line or comment — silently ignored.
    Ignore,
    /// Unrecognized input; carry a short reason for the error reply.
    Unknown(String),
}

/// Parse a single trimmed input line into a [`Parsed`] action.
///
/// Pure (no I/O) so it is straightforward to unit-test. Emotion/default names
/// keep their case but are matched case-insensitively by the catalog later;
/// here we only split the verb from its argument.
fn parse(line: &str) -> Parsed {
    let mut tokens = line.split_whitespace();
    let verb = match tokens.next() {
        Some(v) => v.to_ascii_lowercase(),
        None => return Parsed::Ignore,
    };
    // The remainder, rejoined so multi-word names (e.g. `default big smile`)
    // survive. Empty if there was no argument.
    let arg: String = tokens.collect::<Vec<_>>().join(" ");

    match verb.as_str() {
        "help" | "?" => Parsed::Help,
        "quit" | "exit" => Parsed::Quit,
        "clear" => Parsed::Command(StateCommand::ClearOverride),
        "emotion" => match arg.is_empty() {
            false => Parsed::Command(StateCommand::TriggerEmotion(arg)),
            true => Parsed::Unknown("usage: emotion <name>".into()),
        },
        "default" => match arg.is_empty() {
            false => Parsed::Command(StateCommand::SetDefault(arg)),
            true => Parsed::Unknown("usage: default <name>".into()),
        },
        "mouth" => {
            if arg.is_empty() {
                return Parsed::Unknown(
                    "usage: mouth <closed|partial|medium|open|auto>".into(),
                );
            }
            if arg.eq_ignore_ascii_case("auto") {
                return Parsed::Command(StateCommand::ClearMouthOverride);
            }
            match MouthState::from_str_ci(&arg) {
                Some(m) => Parsed::Command(StateCommand::SetMouthOverride(m)),
                None => Parsed::Unknown(format!(
                    "invalid mouth: {arg} (closed|partial|medium|open|auto)"
                )),
            }
        }
        "viseme" => {
            if arg.is_empty() {
                return Parsed::Unknown(format!(
                    "usage: viseme <{}|auto>",
                    Viseme::ALL
                        .iter()
                        .map(|v| v.as_str())
                        .collect::<Vec<_>>()
                        .join("|")
                ));
            }
            if arg.eq_ignore_ascii_case("auto") {
                return Parsed::Command(StateCommand::ClearMouthOverride);
            }
            match Viseme::from_str_ci(&arg) {
                Some(v) => Parsed::Command(StateCommand::SetVisemeOverride(v)),
                None => Parsed::Unknown(format!(
                    "invalid viseme: {arg} (aa_ah|ee_ih|oh_ou|oo_w|mbp|fv|s_z|d_t_n|l_r|auto)"
                )),
            }
        }
        "eyes" => {
            if arg.is_empty() {
                return Parsed::Unknown(
                    "usage: eyes <open|closed|auto>".into(),
                );
            }
            if arg.eq_ignore_ascii_case("auto") {
                return Parsed::Command(StateCommand::ClearEyesOverride);
            }
            match EyeState::from_str_ci(&arg) {
                Some(e) => Parsed::Command(StateCommand::SetEyesOverride(e)),
                None => Parsed::Unknown(format!(
                    "invalid eyes: {arg} (open|closed|auto)"
                )),
            }
        }
        other => Parsed::Unknown(format!("unknown command: {other}")),
    }
}

/// If `cmd` names an emotion that isn't in the catalog, return a heads-up so
/// the operator knows it'll fall back to the default eyes (rather than silently
/// doing nothing). The command is still forwarded either way.
pub(crate) fn emotion_warning(
    cmd: &StateCommand,
    catalog: &AssetCatalog,
) -> Option<String> {
    let name = match cmd {
        StateCommand::TriggerEmotion(n) | StateCommand::SetDefault(n) => n,
        _ => return None,
    };
    if name.is_empty() || catalog.has_emotion(name) {
        None
    } else {
        Some(format!(
            "warning: '{name}' is not in the catalog; using default eyes"
        ))
    }
}

/// Spawn the stdin reader on a **dedicated OS thread** (not the tokio runtime).
///
/// This is deliberate: a blocking `read()` on stdin cannot be cancelled, so if
/// it ran on tokio's blocking pool the runtime's `Drop` would hang on it at
/// shutdown and `Ctrl-C` would wedge the process. A plain OS thread is killed
/// outright when the process exits (it is never joined), so shutdown stays
/// clean.
///
/// The reader is **process-lifetime**: it is spawned once by the supervisor
/// and routes each command into whatever pipeline core is currently running
/// (via [`CoreHandles`]), so typed commands keep working across hot reloads —
/// including while no core is running (a config that failed to load), when
/// `reload` is exactly how you recover. It runs until stdin closes (EOF) or a
/// `quit`/`exit` command arrives (which fires the process shutdown signal).
pub fn spawn_stdin(
    cores: Arc<CoreHandles>,
    reload: std::sync::Arc<tokio::sync::Notify>,
    shutdown: tokio::sync::watch::Sender<bool>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("control".into())
        .spawn(move || {
            let stdin = std::io::stdin();
            let mut line = String::new();
            info!(
                "control interface ready on stdin — type `help` for commands \
                 (Ctrl-C to quit)"
            );
            // Lock once for the lifetime of the thread.
            let mut lock = stdin.lock();
            loop {
                line.clear();
                match lock.read_line(&mut line) {
                    Ok(0) => {
                        // EOF: no more commands. Leave the avatar running.
                        info!("stdin closed; control interface idle");
                        return;
                    }
                    Ok(_) if line.trim().eq_ignore_ascii_case("reload") => {
                        info!(
                            "reload requested via stdin; rebuilding pipeline"
                        );
                        reload.notify_one();
                    }
                    Ok(_) => match parse(line.trim()) {
                        Parsed::Ignore => {}
                        Parsed::Help => print!("{HELP_TEXT}"),
                        Parsed::Quit => {
                            let _ = shutdown.send(true);
                            return;
                        }
                        Parsed::Unknown(msg) => eprintln!("? {msg}"),
                        Parsed::Command(cmd) => {
                            let Some(core) = cores.current() else {
                                eprintln!(
                                    "? pipeline is not running (config \
                                     failed to load); command ignored — \
                                     fix config.toml, then `reload`"
                                );
                                continue;
                            };
                            if let Some(w) =
                                emotion_warning(&cmd, &core.catalog)
                            {
                                eprintln!("{w}");
                            }
                            if core.cmd_tx.send(cmd).is_err() {
                                eprintln!(
                                    "? pipeline is restarting; command dropped"
                                );
                            }
                        }
                    },
                    Err(e) => {
                        eprintln!("stdin read error: {e}");
                        return;
                    }
                }
            }
        })
        .expect("spawn control thread")
}

/// The help text shown by the `help` / `?` command.
const HELP_TEXT: &str = "\
Rusty-Tuber commands (case-insensitive):
  emotion <name>          trigger an eye-expression set (auto-reverts on timer)
  clear                   drop the emotion override (return to resting face)
  default <name>          change the resting emotion
  mouth <closed|partial|medium|open>  force a mouth level (ignores mic)
  mouth auto              resume mic-driven mouth
  viseme <name>           force a viseme shape (viseme mode; aa_ah|ee_ih|oh_ou|oo_w|mbp|fv|s_z|d_t_n|l_r)
  viseme auto             resume the viseme classifier
  reload                  re-read config.toml and rebuild (character, model, settings)
  eyes <open|closed>      force eyes (pauses blinking)
  eyes auto               resume blinking
  help | ?                show this message
  quit | exit             shut down
";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_emotion_and_clear() {
        assert_eq!(
            parse("emotion happy"),
            Parsed::Command(StateCommand::TriggerEmotion("happy".into()))
        );
        assert_eq!(
            parse("clear"),
            Parsed::Command(StateCommand::ClearOverride)
        );
    }

    #[test]
    fn parses_default() {
        assert_eq!(
            parse("default surprised"),
            Parsed::Command(StateCommand::SetDefault("surprised".into()))
        );
        // multi-word name is preserved (catalog matches case-insensitively)
        assert_eq!(
            parse("default Big Smile"),
            Parsed::Command(StateCommand::SetDefault("Big Smile".into()))
        );
    }

    #[test]
    fn parses_mouth_variants() {
        assert_eq!(
            parse("mouth open"),
            Parsed::Command(StateCommand::SetMouthOverride(MouthState::Open))
        );
        assert_eq!(
            parse("MOUTH Partial"),
            Parsed::Command(StateCommand::SetMouthOverride(
                MouthState::Partial
            ))
        );
        assert_eq!(
            parse("mouth auto"),
            Parsed::Command(StateCommand::ClearMouthOverride)
        );
    }

    #[test]
    fn parses_viseme_variants() {
        assert_eq!(
            parse("viseme s_z"),
            Parsed::Command(StateCommand::SetVisemeOverride(Viseme::Sz))
        );
        assert_eq!(
            parse("VISEME L-R"),
            Parsed::Command(StateCommand::SetVisemeOverride(Viseme::LR))
        );
        assert_eq!(
            parse("viseme auto"),
            Parsed::Command(StateCommand::ClearMouthOverride)
        );
    }

    #[test]
    fn parses_eyes_variants() {
        assert_eq!(
            parse("eyes closed"),
            Parsed::Command(StateCommand::SetEyesOverride(EyeState::Closed))
        );
        assert_eq!(
            parse("EYES AUTO"),
            Parsed::Command(StateCommand::ClearEyesOverride)
        );
    }

    #[test]
    fn parses_meta_commands() {
        assert_eq!(parse("help"), Parsed::Help);
        assert_eq!(parse("?"), Parsed::Help);
        assert_eq!(parse("quit"), Parsed::Quit);
        assert_eq!(parse("exit"), Parsed::Quit);
        assert_eq!(parse(""), Parsed::Ignore);
        assert_eq!(parse("   "), Parsed::Ignore);
    }

    #[test]
    fn rejects_unknown_and_malformed() {
        assert!(matches!(parse("garbage"), Parsed::Unknown(_)));
        assert!(matches!(parse("emotion"), Parsed::Unknown(_)));
        assert!(matches!(parse("mouth"), Parsed::Unknown(_)));
        assert!(matches!(parse("mouth grin"), Parsed::Unknown(_)));
        assert!(matches!(parse("eyes sideways"), Parsed::Unknown(_)));
    }

    #[test]
    fn core_handles_install_and_clear() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().to_path_buf();
        std::fs::create_dir_all(root.join("base")).unwrap();
        std::fs::create_dir_all(root.join("mouths")).unwrap();
        std::fs::write(root.join("base/body.png"), b"png").unwrap();
        std::fs::write(root.join("mouths/closed.png"), b"png").unwrap();
        std::fs::write(root.join("mouths/open.png"), b"png").unwrap();
        let catalog = Arc::new(AssetCatalog::load(&root).unwrap());

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let handles = CoreHandles::new();
        assert!(handles.current().is_none());
        handles.install(CoreControl {
            cmd_tx: tx,
            catalog,
        });
        let core = handles.current().expect("installed");
        core.cmd_tx.send(StateCommand::ClearOverride).unwrap();
        assert!(rx.try_recv().is_ok());
        handles.clear();
        assert!(handles.current().is_none());
        // The cloned handle still works (frontends may hold a snapshot).
        assert!(core.cmd_tx.send(StateCommand::ClearOverride).is_ok());
    }
}
