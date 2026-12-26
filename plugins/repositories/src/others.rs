//! What comes from other plugins, asked through the product's command
//! line: agent runs and the agents known (the agents plugin), commands
//! (the audit log). The answers are JSON, one object a line, and are read
//! as text from a stranger: a limit for each line and for the whole, and
//! the whole answer or nothing.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::model::{AgentStart, CommandFact, RunFact, RunState};
use crate::scan::arrange::Run;
use crate::scan::proc::{Output, Stop};
use crate::scan::text;

/// How long a question to the audit log may take.
pub const HISTORY_TIME: Duration = Duration::from_secs(10);
/// How long a question to the agents plugin may take. The command itself
/// gives up after about 20 seconds and says why, so this is a little more:
/// its own sentence wins, and this limit ends only a command that hangs.
pub const AGENTS_TIME: Duration = Duration::from_secs(25);
/// Longest line of an answer.
pub const MAX_LINE: usize = 64 << 10;
/// Longest answer.
pub const MAX_ANSWER: usize = 16 << 20;
/// Most runs asked for in one question.
const RUNS: &str = "5000";
/// Most commands asked for at once.
const COMMANDS: &str = "2000";
/// How far back the first question goes.
const SINCE: &str = "90d";
/// Most agents known.
const MAX_AGENTS: usize = 64;
/// Most words of a command line that starts an agent.
const MAX_WORDS: usize = 32;

/// An answer of another plugin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Told<T> {
    /// The whole answer.
    Whole(T),
    /// The plugin says that it is switched off.
    Off,
    /// No answer: one plain sentence.
    Not(String),
}

/// The runs of one answer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Runs {
    /// The runs.
    pub runs: Vec<Run>,
    /// The agents plugin's clock when it answered: the next question asks
    /// for what changed since then.
    pub as_of_ms: Option<u64>,
}

/// One command of the audit log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    /// The folder it ran in.
    pub cwd: PathBuf,
    /// What the screen shows.
    pub fact: CommandFact,
}

fn words(w: &[&str]) -> Vec<OsString> {
    w.iter().map(OsString::from).collect()
}

/// The question for the agents known.
#[must_use]
pub fn agents_question() -> Vec<OsString> {
    words(&["ctl", "agents", "list", "--json"])
}

/// The question for the runs in `under` and below it: of the last 90 days,
/// or those that changed since `since_ms` (the [`Runs::as_of_ms`] of the
/// last answer).
#[must_use]
pub fn runs_question(under: &Path, since_ms: Option<u64>) -> Vec<OsString> {
    let mut q = words(&["ctl", "agents", "runs", "--json", "--under"]);
    q.push(under.into());
    match since_ms {
        Some(ms) => {
            q.push("--since-ms".into());
            q.push(ms.to_string().into());
        }
        None => q.extend(words(&["--since", SINCE])),
    }
    q.extend(words(&["--limit", RUNS]));
    q
}

/// The question for the newest commands anywhere on this computer.
#[must_use]
pub fn commands_question() -> Vec<OsString> {
    words(&[
        "ctl", "history", "search", "--json", "--since", SINCE, "--limit", COMMANDS,
    ])
}

/// The question for the commands that name `folder` somewhere.
#[must_use]
pub fn folder_question(folder: &Path) -> Vec<OsString> {
    let mut q = words(&["ctl", "history", "search", "--json"]);
    q.push(folder.into());
    q.extend(words(&["--limit", "50"]));
    q
}

const NOT_UNDERSTOOD: &str = "The answer was not understood.";

/// Goes through the lines of an answer. `take` gets every object but the
/// end, and says whether it was one of the rows the last line counts. Kinds
/// of lines and fields it does not know are passed over.
fn lines(out: &[u8], mut take: impl FnMut(&str, &Value) -> bool) -> Told<()> {
    let bad = || Told::Not(NOT_UNDERSTOOD.to_owned());
    if out.len() > MAX_ANSWER {
        return bad();
    }
    let mut rows = 0u64;
    let mut ended = false;
    let mut state = None;
    for line in out.split(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        if ended || line.len() > MAX_LINE {
            return bad();
        }
        let Ok(v) = serde_json::from_slice::<Value>(line) else {
            return bad();
        };
        if v.get("v").and_then(Value::as_u64) != Some(1) {
            return bad();
        }
        let message = |v: &Value| {
            v.get("message")
                .and_then(Value::as_str)
                .map(|m| text::clean(m.trim(), text::SUBJECT))
                .filter(|m| !m.is_empty())
        };
        if let Some(e) = v.get("error") {
            return Told::Not(message(e).unwrap_or_else(|| NOT_UNDERSTOOD.to_owned()));
        }
        match v.get("type").and_then(Value::as_str) {
            Some("status") => {
                take("status", &v);
                state = match v.get("state").and_then(Value::as_str) {
                    Some("on") => None,
                    Some("off") => Some(Told::Off),
                    Some("no-daemon") => {
                        Some(Told::Not(message(&v).unwrap_or_else(|| {
                            "The session daemon is not running.".to_owned()
                        })))
                    }
                    _ => Some(Told::Not(
                        message(&v).unwrap_or_else(|| "It could not be reached.".to_owned()),
                    )),
                };
            }
            Some("end") => {
                let n = v.get("count").or_else(|| v.get("rows"));
                if n.and_then(Value::as_u64) != Some(rows) {
                    return bad();
                }
                ended = true;
            }
            Some(kind) => rows += u64::from(take(kind, &v)),
            None => return bad(),
        }
    }
    match state {
        Some(s) => s,
        None if ended => Told::Whole(()),
        None => bad(),
    }
}

fn whole<T>(told: Told<()>, value: T) -> Told<T> {
    match told {
        Told::Whole(()) => Told::Whole(value),
        Told::Off => Told::Off,
        Told::Not(s) => Told::Not(s),
    }
}

/// An answer of the agents plugin begins with its state. One without is
/// not taken for "no runs", whatever the command's exit code was.
fn with_state<T>(told: Told<T>, said: bool) -> Told<T> {
    match told {
        Told::Whole(_) if !said => Told::Not(NOT_UNDERSTOOD.to_owned()),
        t => t,
    }
}

fn string<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

fn number(v: &Value, key: &str) -> Option<u64> {
    v.get(key).and_then(Value::as_u64)
}

/// A folder of this computer: absolute, without control characters.
fn folder(v: &Value, key: &str) -> Option<PathBuf> {
    let s = string(v, key)?;
    if s.len() > text::PATH || s.chars().any(char::is_control) {
        return None;
    }
    let p = PathBuf::from(s);
    p.is_absolute().then_some(p)
}

/// A command line another plugin gives: a program by its bare name, never
/// a path, and words without control characters.
fn command_line(v: Option<&Value>) -> Option<Vec<String>> {
    let list = v?.as_array()?;
    if !(1..=MAX_WORDS).contains(&list.len()) {
        return None;
    }
    let line: Vec<String> = list
        .iter()
        .map(|w| {
            w.as_str()
                .filter(|w| w.len() <= text::PATH && !w.chars().any(text::is_hidden))
                .map(str::to_owned)
        })
        .collect::<Option<_>>()?;
    let program = &line[0];
    (text::is_word(program) && !program.starts_with(['-', '.'])).then_some(line)
}

fn run_of(v: &Value) -> Option<Run> {
    let id = string(v, "id").filter(|i| {
        (1..=64).contains(&i.len())
            && i.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    })?;
    let agent = string(v, "agent").filter(|a| text::is_word(a))?;
    let title = string(v, "title")
        .map(|t| text::clean(t, text::NAME))
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| agent.to_owned());
    let started_ms = number(v, "started_ms")?;
    let state = match string(v, "state")? {
        "working" => RunState::Working,
        "waiting" => RunState::Waiting,
        "ended" => RunState::Ended,
        _ => return None,
    };
    let ended_ms = number(v, "ended_ms").filter(|_| state == RunState::Ended);
    Some(Run {
        id: id.to_owned(),
        changed_ms: number(v, "changed_ms").unwrap_or(started_ms),
        fact: RunFact {
            agent: agent.to_owned(),
            title,
            cwd: folder(v, "cwd")?,
            started_ms,
            // An end without a time is as old as its last change.
            ended_ms: ended_ms.or_else(|| {
                (state == RunState::Ended).then(|| number(v, "changed_ms").unwrap_or(started_ms))
            }),
            end_known: v.get("end_known").and_then(Value::as_bool).unwrap_or(true),
            state,
            resume: command_line(v.get("resume")),
        },
    })
}

/// Reads the answer to [`runs_question`]. A run that makes no sense is
/// left out; the others stay.
#[must_use]
pub fn parse_runs(out: &[u8]) -> Told<Runs> {
    let mut answer = Runs::default();
    let mut said = false;
    let told = lines(out, |kind, v| {
        match kind {
            "run" => answer.runs.extend(run_of(v)),
            "status" => {
                said = true;
                answer.as_of_ms = number(v, "as_of_ms");
            }
            _ => {}
        }
        kind == "run"
    });
    with_state(whole(told, answer), said)
}

/// Reads the answer to [`agents_question`].
#[must_use]
pub fn parse_agents(out: &[u8]) -> Told<Vec<AgentStart>> {
    let mut agents: Vec<AgentStart> = Vec::new();
    let mut said = false;
    let told = lines(out, |kind, v| {
        if kind != "agent" {
            said |= kind == "status";
            return false;
        }
        if let (Some(name), Some(argv)) = (
            string(v, "name").filter(|n| text::is_word(n)),
            command_line(v.get("start")),
        ) && agents.len() < MAX_AGENTS
            && !agents.iter().any(|a| a.name == name)
        {
            agents.push(AgentStart {
                name: name.to_owned(),
                title: string(v, "title")
                    .map(|t| text::clean(t, text::NAME))
                    .filter(|t| !t.is_empty())
                    .unwrap_or_else(|| name.to_owned()),
                argv,
            });
        }
        true
    });
    with_state(whole(told, agents), said)
}

/// The first label of a host name, in lower case.
fn label(host: &str) -> String {
    host.split('.').next().unwrap_or("").to_lowercase()
}

/// Reads the answer to [`commands_question`] and [`folder_question`],
/// newest first. Left out is what ran on another computer: over a
/// connection the terminal knows, or where the shell said another host
/// than `this_host`.
#[must_use]
pub fn parse_commands(out: &[u8], this_host: Option<&str>) -> Told<Vec<Command>> {
    let mut commands = Vec::new();
    let is_set = |v: &Value, k: &str| v.get(k).is_some_and(|x| !x.is_null());
    let told = lines(out, |kind, v| {
        if kind != "row" {
            return false;
        }
        let elsewhere = is_set(v, "via")
            || match (string(v, "host").filter(|h| !h.is_empty()), this_host) {
                (Some(h), Some(here)) => {
                    label(h) != label(here) && !h.eq_ignore_ascii_case("localhost")
                }
                (Some(_), None) => is_set(v, "inside"),
                (None, _) => false,
            };
        let is_command = matches!(string(v, "kind"), Some("command" | "running"));
        if is_command
            && !elsewhere
            && let (Some(cwd), Some(at_ms)) = (folder(v, "cwd"), number(v, "at"))
        {
            commands.push(Command {
                cwd,
                fact: CommandFact {
                    command: text::clean(string(v, "command").unwrap_or(""), text::SUBJECT),
                    at_ms,
                    exit: v
                        .get("exit")
                        .and_then(Value::as_i64)
                        .and_then(|e| i32::try_from(e).ok()),
                },
            });
        }
        true
    });
    commands.sort_by_key(|c| std::cmp::Reverse(c.fact.at_ms));
    whole(told, commands)
}

/// This computer's name, from where the window looks for it too, in the
/// window's order: the system call on macOS, a file on Linux, the
/// environment on Windows.
#[must_use]
pub fn this_host() -> Option<String> {
    let file = |p: &str| std::fs::read_to_string(p).ok();
    let known = |n: String| Some(n.trim().to_owned()).filter(|n| !n.is_empty());
    crabitty_core::elevation::kernel_host_name()
        .and_then(known)
        .or_else(|| file("/proc/sys/kernel/hostname").and_then(known))
        .or_else(|| file("/etc/hostname").and_then(known))
        .or_else(|| std::env::var("COMPUTERNAME").ok().and_then(known))
        .or_else(|| std::env::var("HOSTNAME").ok().and_then(known))
}

/// Turns what the product's program gave into an answer. `who` begins the
/// sentence when there is none ("The agents plugin").
pub fn told<T>(
    who: &str,
    ran: Result<Output, Stop>,
    parse: impl FnOnce(&[u8]) -> Told<T>,
) -> Option<Told<T>> {
    let o = match ran {
        Ok(o) => o,
        Err(Stop::Cancelled) => return None,
        Err(Stop::NotFound) => {
            return Some(Told::Not(format!(
                "{who} cannot be asked: the program {} was not found. After an update, close this \
                 screen and open it again.",
                crabitty_brand::SESSION_BINARY_NAME
            )));
        }
        Err(Stop::Start(why)) => {
            return Some(Told::Not(format!("{who} cannot be asked: {why}.")));
        }
        Err(Stop::TimedOut) => {
            return Some(Told::Not(format!("{who} did not answer in time.")));
        }
        Err(Stop::TooMuch) => {
            return Some(Told::Not(format!("{who} gave an answer that is too long.")));
        }
    };
    if o.out.iter().all(u8::is_ascii_whitespace) {
        let said = text::first_line(&o.err, text::SUBJECT);
        return Some(Told::Not(if said.is_empty() {
            format!("{who} did not answer.")
        } else {
            format!(
                "{who} did not answer: {}.",
                said.trim_end_matches(['.', ' '])
            )
        }));
    }
    Some(match (parse(&o.out), o.code) {
        // 0: some rows, 1: none. Any other end is not a whole answer.
        (Told::Whole(_), code) if !matches!(code, Some(0 | 1)) => {
            Told::Not(format!("{who} stopped in the middle of its answer."))
        }
        (Told::Not(s), _) if s == NOT_UNDERSTOOD => {
            Told::Not(format!("The answer of {} was not understood.", lower(who)))
        }
        (t, _) => t,
    })
}

/// `The agents plugin` inside a sentence.
fn lower(who: &str) -> String {
    match who.strip_prefix("The ") {
        Some(rest) => format!("the {rest}"),
        None => who.to_owned(),
    }
}

/// Puts newer runs into the ones known: by id, the newer one stays.
pub fn merge(known: &mut Vec<Run>, newer: Vec<Run>) {
    /// Most runs held.
    const MAX_RUNS: usize = 20_000;
    let mut at: std::collections::HashMap<String, usize> = known
        .iter()
        .enumerate()
        .map(|(i, r)| (r.id.clone(), i))
        .collect();
    for r in newer {
        match at.get(&r.id) {
            Some(&i) if known[i].changed_ms <= r.changed_ms => known[i] = r,
            Some(_) => {}
            None => {
                at.insert(r.id.clone(), known.len());
                known.push(r);
            }
        }
    }
    if known.len() > MAX_RUNS {
        known.sort_by_key(|r| std::cmp::Reverse(r.changed_ms));
        known.truncate(MAX_RUNS);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder of this system, as JSON text without its quotes.
    fn dir(p: &str) -> String {
        if cfg!(windows) {
            format!("C:\\\\{}", p.replace('/', "\\\\"))
        } else {
            format!("/{p}")
        }
    }

    fn path(p: &str) -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(format!("C:\\{}", p.replace('/', "\\")))
        } else {
            PathBuf::from(format!("/{p}"))
        }
    }

    const ON: &str = r#"{"v":1,"type":"status","state":"on","message":null}"#;

    /// Reads runs after the line that says the plugin is on.
    fn after_on(s: &str) -> Told<Runs> {
        parse_runs(format!("{ON}\n{s}").as_bytes())
    }

    fn run_line(id: &str, more: &str) -> String {
        format!(
            r#"{{"v":1,"type":"run","id":"{id}","agent":"claude","title":"Claude Code","cwd":"{}","started_ms":10,"start_from":"hook","state":"working","changed_ms":20{more}}}"#,
            dir("code/one")
        )
    }

    // Broken, the agents column would be empty or show wrong runs.
    #[test]
    fn runs_are_read() {
        let text = format!(
            "{}\n{}\n{}\n{}\n",
            r#"{"v":1,"type":"status","state":"on","message":null,"keep_days":90,"as_of_ms":44}"#,
            run_line(
                "a",
                r#","resume":["claude","--resume","x"],"later":{"a":1}"#
            ),
            run_line("b", "").replace("working", "ended"),
            "{\"v\":1,\"type\":\"new\"}\n{\"v\":1,\"type\":\"end\",\"count\":2,\"more\":true,\"left_out\":0}"
        );
        let Told::Whole(Runs { runs, as_of_ms }) = parse_runs(text.as_bytes()) else {
            panic!("not read");
        };
        assert_eq!((runs.len(), as_of_ms), (2, Some(44)));
        assert_eq!(runs[0].fact.cwd, path("code/one"));
        assert_eq!(runs[0].fact.state, RunState::Working);
        assert_eq!(runs[0].used_ms(), 20);
        assert_eq!(
            runs[0].fact.resume.as_deref(),
            Some(&["claude", "--resume", "x"].map(str::to_owned)[..])
        );
        assert_eq!(runs[1].fact.ended_ms, Some(20));
        // Nothing new since the last question.
        let end = "{\"v\":1,\"type\":\"end\",\"count\":0}\n";
        let none = after_on(end);
        assert_eq!(none, Told::Whole(Runs::default()));
        // Without its state it is no answer at all.
        assert!(matches!(parse_runs(end.as_bytes()), Told::Not(_)));
        assert!(matches!(parse_agents(end.as_bytes()), Told::Not(_)));
    }

    // Broken, "off" would look like a fault, or a fault like "no runs".
    #[test]
    fn the_state_of_the_plugin_is_said() {
        let status =
            |s: &str| parse_runs(format!("{{\"v\":1,\"type\":\"status\",{s}}}\n").as_bytes());
        assert_eq!(status(r#""state":"off""#), Told::Off);
        assert_eq!(
            status(r#""state":"no-daemon","message":"It does not run.""#),
            Told::Not("It does not run.".into())
        );
        assert!(matches!(status(r#""state":"no-daemon""#), Told::Not(_)));
        assert!(matches!(status(r#""state":"not-reachable""#), Told::Not(_)));
        assert!(matches!(status(r#""state":"on""#), Told::Not(_)), "no end");
        let error = parse_runs(br#"{"v":1,"error":{"name":"usage","message":"No\u001b."}}"#);
        assert_eq!(error, Told::Not("No.".into()));
    }

    // Broken, a cut or hostile answer would be shown as if it were whole,
    // or a command line from it could start a program by its path.
    #[test]
    fn hostile_answers() {
        let end = "\n{\"v\":1,\"type\":\"end\",\"count\":1}\n";
        let not = |s: &str| assert!(matches!(after_on(s), Told::Not(_)), "{s}");
        not("");
        not("nonsense");
        not("[]\n");
        not(&run_line("a", ""));
        not(&format!("{}{end}{}", run_line("a", ""), run_line("b", "")));
        not(&format!(
            "{}\n{}{end}",
            run_line("a", ""),
            run_line("b", "")
        ));
        not(&format!(
            "{}{end}",
            run_line("a", "").replace("\"v\":1", "\"v\":2")
        ));
        not(&format!("{}{end}", run_line(&"a".repeat(MAX_LINE), "")));
        not(&format!("{}{}", "[".repeat(60_000), end));
        let huge = vec![b'\n'; MAX_ANSWER + 1];
        assert!(matches!(parse_runs(&huge), Told::Not(_)));

        // One strange run is left out; it still counts as sent.
        for (from, to) in [
            ("\"id\":\"a\"", "\"id\":\"../a\""),
            ("\"claude\"", "\"cl aude\""),
            ("working", "sleeping"),
            ("\"started_ms\":10", "\"started_ms\":-1"),
            (dir("code/one").as_str(), "code/one"),
            (dir("code/one").as_str(), dir("code/\\u0007").as_str()),
        ] {
            let line = run_line("a", "");
            assert!(line.contains(from), "{from}");
            let got = after_on(&format!("{}{end}", line.replace(from, to)));
            assert_eq!(got, Told::Whole(Runs::default()), "{to}");
        }
        for resume in [
            r#"["/bin/sh","-c","x"]"#,
            r#"["..\\x"]"#,
            r#"["-x"]"#,
            r#"[]"#,
            r#"["claude",1]"#,
            r#"["claude","a\u001bb"]"#,
            r#""claude""#,
        ] {
            let line = run_line("a", &format!(",\"resume\":{resume}"));
            let Told::Whole(r) = after_on(&format!("{line}{end}")) else {
                panic!("{resume}");
            };
            assert_eq!(r.runs[0].fact.resume, None, "{resume}");
        }
    }

    // Broken, the list for "start an agent" would be empty, hold one
    // agent twice, or start something else.
    #[test]
    fn agents_are_read() {
        let text = r#"{"v":1,"type":"agent","name":"claude","title":"Claude Code","start":["claude"]}
{"v":1,"type":"agent","name":"claude","title":"Again","start":["claude"]}
{"v":1,"type":"agent","name":"bad","title":"Bad","start":["./bad"]}
{"v":1,"type":"agent","name":"agy","title":"","start":["agy","chat"]}
{"v":1,"type":"end","count":4}
"#;
        let Told::Whole(a) = parse_agents(format!("{ON}\n{text}").as_bytes()) else {
            panic!("not read");
        };
        let got: Vec<(&str, &str)> = a
            .iter()
            .map(|a| (a.name.as_str(), a.title.as_str()))
            .collect();
        assert_eq!(got, [("claude", "Claude Code"), ("agy", "agy")]);
        assert_eq!(a[1].argv, ["agy", "chat"]);
    }

    // Broken, a command typed on another computer would count as use of
    // the folder of the same name here.
    #[test]
    fn commands_are_read_and_those_of_other_computers_left_out() {
        let row = |at: u64, more: &str| {
            format!(
                r#"{{"v":1,"type":"row","kind":"command","at":{at},"exit":1,"command":"make\ntest","cwd":"{}"{more}}}"#,
                dir("code/one")
            )
        };
        let text = [
            row(1, ""),
            row(5, r#","host":"desk.example","via":null"#),
            row(6, r#","host":"far""#),
            row(7, r#","via":{"alias":"far"}"#),
            row(8, "").replace("\"command\",\"at\"", "\"session\",\"at\""),
            r#"{"v":1,"type":"source","id":"local","state":"done"}"#.to_owned(),
            r#"{"v":1,"type":"end","rows":5,"next":null,"truncated":true}"#.to_owned(),
        ]
        .join("\r\n");
        let Told::Whole(c) = parse_commands(text.as_bytes(), Some("Desk")) else {
            panic!("not read");
        };
        assert_eq!(
            c.iter().map(|c| c.fact.at_ms).collect::<Vec<_>>(),
            [5, 1],
            "newest first"
        );
        assert_eq!(c[0].fact.command, "make test");
        assert_eq!(
            (c[0].fact.exit, c[0].cwd.clone()),
            (Some(1), path("code/one"))
        );
        // Without a name for this computer only what is sure is left out.
        let Told::Whole(c) = parse_commands(text.as_bytes(), None) else {
            panic!("not read");
        };
        assert_eq!(c.len(), 3);
    }

    // Broken, the head line would show a wrong reason, or nothing would
    // be said when the program is missing.
    #[test]
    fn every_way_to_fail_is_a_sentence() {
        let who = "The agents plugin";
        let out = |code, out: &str, err: &str| {
            Ok(Output {
                code: Some(code),
                out: out.into(),
                err: err.into(),
            })
        };
        let end = &format!("{ON}\n{{\"v\":1,\"type\":\"end\",\"count\":0}}\n");
        assert_eq!(
            told(who, out(1, end, ""), parse_runs),
            Some(Told::Whole(Runs::default()))
        );
        assert_eq!(told(who, Err(Stop::Cancelled), parse_runs), None);
        for r in [
            out(7, end, ""),
            out(2, "", "unknown command\n"),
            out(0, "", ""),
            out(0, "rubbish", ""),
            Err(Stop::NotFound),
            Err(Stop::TimedOut),
            Err(Stop::TooMuch),
            Err(Stop::Start("no".into())),
        ] {
            match told(who, r.clone(), parse_runs) {
                Some(Told::Not(s)) => assert!(s.ends_with('.') && s.contains("gents"), "{s}"),
                t => panic!("{r:?}: {t:?}"),
            }
        }
    }

    // Broken, runs that changed between two questions would be missed,
    // shown twice, or keep an old state.
    #[test]
    fn only_what_changed_is_asked_for_again() {
        let q = runs_question(&path("code"), Some(1_234));
        assert_eq!(q[5], path("code").into_os_string());
        assert_eq!(
            (q[6].to_str(), q[7].to_str()),
            (Some("--since-ms"), Some("1234"))
        );
        let q = runs_question(&path("code"), None);
        assert_eq!(
            (q[6].to_str(), q[7].to_str()),
            (Some("--since"), Some("90d"))
        );
        let one = |id: &str, changed: u64| {
            let text = format!(
                "{}\n{{\"v\":1,\"type\":\"end\",\"count\":1}}",
                run_line(id, "").replace("\"changed_ms\":20", &format!("\"changed_ms\":{changed}"))
            );
            match after_on(&text) {
                Told::Whole(mut r) => r.runs.remove(0),
                t => panic!("{t:?}"),
            }
        };
        let mut known = vec![one("a", 20), one("b", 20)];
        merge(&mut known, vec![one("a", 30), one("b", 10), one("c", 5)]);
        let got: Vec<(&str, u64)> = known
            .iter()
            .map(|r| (r.id.as_str(), r.changed_ms))
            .collect();
        assert_eq!(got, [("a", 30), ("b", 20), ("c", 5)]);
    }
}
