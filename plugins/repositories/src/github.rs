//! Pull requests and the last CI run through the person's own `gh`, asked
//! only when the details of a repository are opened. `gh` runs in the
//! screen's state folder, never in the repository, because it would start
//! git there.

use std::ffi::OsString;
use std::time::Duration;

use serde::Deserialize;

use crate::model::{CiFact, CiState, GithubFacts, PullFact};
use crate::scan::proc::{Output, Stop};
use crate::scan::text;

/// How long one question may take.
pub const TIME: Duration = Duration::from_secs(10);
/// Most bytes of one answer.
pub const MAX_ANSWER: usize = 1 << 20;
/// How long an answer is kept, in milliseconds.
pub const KEEP_MS: u64 = 5 * 60_000;
/// Most pull requests shown.
const MAX_PULLS: usize = 20;
/// The exit code for "not signed in".
const NOT_SIGNED_IN: i32 = 4;

/// Whether `s` is `owner/name` as github.com allows them.
#[must_use]
pub fn is_name(s: &str) -> bool {
    let part = |p: &str| {
        (1..=100).contains(&p.len())
            && p != "."
            && p != ".."
            && !p.starts_with('-')
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    match s.split_once('/') {
        Some((owner, name)) => part(owner) && part(name),
        None => false,
    }
}

/// `owner/name` of a remote's address on github.com: over http, over ssh,
/// or in the short form `git@github.com:owner/name.git`.
#[must_use]
pub fn name_of(address: &str) -> Option<String> {
    let a = address.trim();
    if a.len() > 1024 {
        return None;
    }
    let (place, path) = if let Some((scheme, rest)) = a.split_once("://") {
        let port = match scheme.to_ascii_lowercase().as_str() {
            "https" => ":443",
            "http" => ":80",
            "ssh" => ":22",
            _ => return None,
        };
        let (place, path) = rest.split_once('/')?;
        (place.strip_suffix(port).unwrap_or(place), path)
    } else {
        a.split_once(':')?
    };
    let host = place.rsplit_once('@').map_or(place, |(_, h)| h);
    if !host.eq_ignore_ascii_case("github.com") {
        return None;
    }
    let path = path.trim_matches('/');
    let name = path.strip_suffix(".git").unwrap_or(path);
    is_name(name).then(|| name.to_owned())
}

/// The question for the open pull requests of `name`.
#[must_use]
pub fn pulls_question(name: &str) -> Vec<OsString> {
    [
        "pr",
        "list",
        "--repo",
        name,
        "--json",
        "number,title,headRefName,isDraft",
        "--limit",
        "20",
    ]
    .map(OsString::from)
    .to_vec()
}

/// The question for the newest CI run of `branch`.
#[must_use]
pub fn run_question(name: &str, branch: &str) -> Vec<OsString> {
    // The branch is joined to its option, so that no name can be read as
    // an option of its own.
    let branch = format!("--branch={branch}");
    [
        "run",
        "list",
        "--repo",
        name,
        &branch,
        "--json",
        "workflowName,status,conclusion,createdAt",
        "--limit",
        "1",
    ]
    .map(OsString::from)
    .to_vec()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pull {
    number: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    head_ref_name: String,
    #[serde(default)]
    is_draft: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Run {
    #[serde(default)]
    workflow_name: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    created_at: String,
}

/// Reads the answer to [`pulls_question`], newest first.
#[must_use]
pub fn parse_pulls(out: &[u8]) -> Option<Vec<PullFact>> {
    if out.len() > MAX_ANSWER {
        return None;
    }
    let mut all: Vec<Pull> = serde_json::from_slice(out).ok()?;
    all.sort_by_key(|p| std::cmp::Reverse(p.number));
    Some(
        all.into_iter()
            .take(MAX_PULLS)
            .map(|p| PullFact {
                number: p.number,
                title: text::clean(&p.title, text::SUBJECT),
                branch: text::clean(&p.head_ref_name, text::BRANCH),
                draft: p.is_draft,
            })
            .collect(),
    )
}

/// Reads the answer to [`run_question`]: the run, or none.
#[must_use]
pub fn parse_run(out: &[u8]) -> Option<Option<CiFact>> {
    if out.len() > MAX_ANSWER {
        return None;
    }
    let all: Vec<Run> = serde_json::from_slice(out).ok()?;
    Some(all.into_iter().next().map(|r| CiFact {
        workflow: text::clean(&r.workflow_name, text::NAME),
        state: match (r.status.as_str(), r.conclusion.as_deref().unwrap_or("")) {
            ("completed", "success") => CiState::Passed,
            ("completed", "failure" | "cancelled" | "timed_out" | "startup_failure") => {
                CiState::Failed
            }
            ("completed", _) => CiState::Other,
            _ => CiState::Running,
        },
        at_ms: text::time_ms(&r.created_at).unwrap_or(0),
    }))
}

/// Why an answer of `gh` cannot be used, as one plain sentence; `None`
/// when it can.
fn refusal(o: &Output) -> Option<String> {
    match o.code {
        Some(0) => None,
        Some(NOT_SIGNED_IN) => Some("You are not signed in to gh.".to_owned()),
        _ => {
            let said = text::first_line(&o.err, text::SUBJECT);
            Some(if said.is_empty() {
                "gh failed without saying why.".to_owned()
            } else {
                format!("gh said: {}.", said.trim_end_matches(['.', ' ']))
            })
        }
    }
}

fn stopped(s: &Stop) -> String {
    match s {
        Stop::NotFound => {
            "The program gh was not found, so pull requests and CI are not shown.".to_owned()
        }
        Stop::Start(why) => format!("gh could not be started: {why}."),
        Stop::TimedOut => "gh did not answer within 10 seconds.".to_owned(),
        Stop::TooMuch => "The answer of gh is too long to read.".to_owned(),
        Stop::Cancelled => "The question to gh was stopped.".to_owned(),
    }
}

/// Asks for the pull requests of `name` and the last run of `branch`;
/// `None` when nobody waits for the answer any more. `ask` runs `gh`.
pub fn read(
    name: &str,
    branch: Option<&str>,
    ask: &dyn Fn(&[OsString]) -> Result<Output, Stop>,
) -> Option<GithubFacts> {
    let answer = |q: &[OsString]| -> Result<Vec<u8>, Option<String>> {
        match ask(q) {
            Err(Stop::Cancelled) => Err(None),
            Err(s) => Err(Some(stopped(&s))),
            Ok(o) => refusal(&o).map_or(Ok(o.out), |why| Err(Some(why))),
        }
    };
    let not_understood = || GithubFacts::Not("The answer of gh was not understood.".to_owned());
    let pulls = match answer(&pulls_question(name)) {
        Ok(out) => match parse_pulls(&out) {
            Some(p) => p,
            None => return Some(not_understood()),
        },
        Err(why) => return why.map(GithubFacts::Not),
    };
    let run = match branch {
        Some(b) if !b.is_empty() && b.len() <= 255 && !b.chars().any(char::is_control) => {
            match answer(&run_question(name, b)) {
                Ok(out) => match parse_run(&out) {
                    Some(r) => r,
                    None => return Some(not_understood()),
                },
                Err(None) => return None,
                // A repository without CI still has pull requests.
                Err(Some(_)) => None,
            }
        }
        _ => None,
    };
    Some(GithubFacts::Read { pulls, run })
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    // Broken, `gh` could be asked about another host, or be given a name
    // that is really an option.
    #[test]
    fn only_addresses_on_github_give_a_name() {
        for good in [
            "https://github.com/o/n",
            "https://github.com/o/n.git",
            "http://github.com/o/n",
            "https://GitHub.com/o/n/",
            "https://someone@github.com/o/n.git",
            "ssh://git@github.com/o/n.git",
            "ssh://git@github.com:22/o/n",
            "git@github.com:o/n.git",
            "github.com:o/n",
        ] {
            assert_eq!(name_of(good).as_deref(), Some("o/n"), "{good}");
        }
        for bad in [
            "https://gitlab.com/o/n",
            "https://github.com.evil.example/o/n",
            "https://evil.example/github.com/o/n",
            "https://github.com@evil.example/o/n",
            "git@evil.example:github.com/o",
            "https://github.com/o",
            "https://github.com/o/n/x",
            "https://github.com/--web/n",
            "https://github.com/o/..",
            "https://github.com/o/n%20",
            "https://github.com/o/n x",
            "file:///github.com/o/n",
            "/srv/git/n",
            "",
        ] {
            assert_eq!(name_of(bad), None, "{bad}");
        }
        assert!(is_name("a-b/c.d_e") && !is_name("a") && !is_name("a/b/c"));
    }

    // Broken, a pull request or a CI run would show a wrong state, or
    // text from GitHub would reach the terminal raw.
    #[test]
    fn answers_are_read() {
        let p = parse_pulls(
            br#"[{"number":3,"title":"a\u001b[2J","headRefName":"f","isDraft":false},
                 {"number":7,"title":"b","headRefName":"g","isDraft":true,"more":1}]"#,
        )
        .expect("parsed");
        assert_eq!((p[0].number, p[0].draft), (7, true));
        assert_eq!(p[1].title, "a[2J");
        let state = |status: &str, conclusion: &str| {
            let t = format!(
                r#"[{{"workflowName":"ci","status":"{status}","conclusion":"{conclusion}","createdAt":"1970-01-01T00:00:01Z"}}]"#
            );
            let r = parse_run(t.as_bytes()).expect("parsed").expect("a run");
            assert_eq!(r.at_ms, 1_000);
            r.state
        };
        assert_eq!(state("completed", "success"), CiState::Passed);
        assert_eq!(state("completed", "timed_out"), CiState::Failed);
        assert_eq!(state("completed", "skipped"), CiState::Other);
        assert_eq!(state("in_progress", ""), CiState::Running);
        assert_eq!(parse_run(b"[]"), Some(None));
        for bad in [&b""[..], b"{}", b"[1]", b"[{\"number\":-1}]"] {
            assert_eq!(parse_pulls(bad), None);
        }
    }

    // Broken, the section would stay empty without a word, or a half
    // answer would be taken for a whole one.
    #[test]
    fn each_way_it_can_fail_has_its_sentence() {
        let out = |code: i32, out: &str, err: &str| {
            Ok(Output {
                code: Some(code),
                out: out.into(),
                err: err.into(),
            })
        };
        let not = |r: Result<Output, Stop>| match read("o/n", None, &|_| r.clone()) {
            Some(GithubFacts::Not(s)) => s,
            other => panic!("{other:?}"),
        };
        assert_eq!(not(out(4, "", "")), "You are not signed in to gh.");
        assert_eq!(
            not(out(1, "", "\nno such place.\n")),
            "gh said: no such place."
        );
        assert!(not(out(0, "nonsense", "")).contains("not understood"));
        assert!(not(Err(Stop::NotFound)).contains("not found"));
        assert_eq!(read("o/n", None, &|_| Err(Stop::Cancelled)), None);

        // Both questions, with the branch as one argument.
        let asked = RefCell::new(Vec::new());
        let got = read("o/n", Some("-x y"), &|q| {
            asked.borrow_mut().push(q.to_vec());
            if q[0] == "run" {
                out(1, "", "no runs")
            } else {
                out(0, "[]", "")
            }
        });
        assert_eq!(
            got,
            Some(GithubFacts::Read {
                pulls: vec![],
                run: None
            })
        );
        let asked = asked.into_inner();
        assert_eq!(asked.len(), 2);
        assert!(asked[1].contains(&OsString::from("--branch=-x y")));
        assert!(asked.iter().all(|q| q[2] == "--repo" && q[3] == "o/n"));
    }
}
