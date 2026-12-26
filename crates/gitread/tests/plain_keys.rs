//! Every key on the list of plain keys, one test each, with the reason
//! why it is there. A key without a test fails
//! `every_plain_key_has_its_test`.
//!
//! Broken, a test here means that a repository with an ordinary setting is
//! no longer read and its row asks the person instead.

use crabitty_gitread::config::{Judgement, judge_text, plain_keys};

/// `section.sub.name` split at the first and the last dot.
fn split(key: &str) -> (&str, Option<&str>, &str) {
    let (section, rest) = key.split_once('.').expect("a section");
    match rest.rsplit_once('.') {
        Some((sub, name)) => (section, Some(sub), name),
        None => (section, None, rest),
    }
}

fn check(key: &str, value: &str, why: &str) {
    let text = match split(key) {
        (section, Some(sub), name) => format!("[{section} \"{sub}\"]\n\t{name} = \"{value}\"\n"),
        (section, None, name) => format!("[{section}]\n\t{name} = \"{value}\"\n"),
    };
    for allow_fetch in [false, true] {
        assert_eq!(
            judge_text(text.as_bytes(), allow_fetch),
            Judgement::Plain,
            "{key} is plain: {why}"
        );
    }
}

macro_rules! plain {
    ($($test:ident: $key:literal = $value:literal, $why:literal;)*) => {
        $(
            #[doc = $why]
            #[test]
            fn $test() {
                check($key, $value, $why);
            }
        )*
        const TESTED: &[&str] = &[$($key),*];
    };
}

/// Broken, someone added a key to the list without writing down here why
/// it can start no program.
#[test]
fn every_plain_key_has_its_test() {
    for listed in plain_keys() {
        let (section, sub, name) = split(&listed);
        let tested = TESTED.iter().any(|key| {
            let (s, u, n) = split(key);
            s == section && n == name && (u == sub || (sub == Some("*") && u.is_some()))
        });
        assert!(tested, "{listed} has no test that says why it is plain");
    }
}

plain! {
    core_fsmonitor: "core.fsmonitor" = "/x/program", "every command switches it off itself";
    core_hookspath: "core.hookspath" = ".husky/_", "every command names an empty folder itself";
    log_showsignature: "log.showsignature" = "true", "every command switches it off itself";
    core_abbrev: "core.abbrev" = "12", "how many digits a shortened object name has";
    core_autocrlf: "core.autocrlf" = "input", "line ends, converted by git's own code";
    core_bare: "core.bare" = "false", "whether there is a work tree";
    core_bigfilethreshold: "core.bigfilethreshold" = "512m", "a size";
    core_checkstat: "core.checkstat" = "minimal", "which file facts git compares";
    core_commentchar: "core.commentchar" = ";", "a character for the message editor's comments";
    core_commitgraph: "core.commitgraph" = "true", "whether git reads one of its own index files";
    core_compression: "core.compression" = "9", "a level for git's own compression";
    core_eol: "core.eol" = "lf", "line ends, converted by git's own code";
    core_filemode: "core.filemode" = "true", "whether the executable bit counts";
    core_fscache: "core.fscache" = "true", "a cache inside git on Windows";
    core_fsmonitorhookversion: "core.fsmonitorhookversion" = "2", "a number for a monitor that every command switches off";
    core_hidedotfiles: "core.hidedotfiles" = "dotGitOnly", "a file attribute on Windows";
    core_ignorecase: "core.ignorecase" = "true", "a fact about the file system, written by init";
    core_logallrefupdates: "core.logallrefupdates" = "true", "whether git keeps its reflogs";
    core_longpaths: "core.longpaths" = "true", "long paths on Windows";
    core_loosecompression: "core.loosecompression" = "1", "a level for git's own compression";
    core_multipackindex: "core.multipackindex" = "true", "whether git reads one of its own index files";
    core_precomposeunicode: "core.precomposeunicode" = "true", "how file names are written on macOS";
    core_preloadindex: "core.preloadindex" = "true", "threads of git itself";
    core_protecthfs: "core.protecthfs" = "true", "refuses more file names";
    core_protectntfs: "core.protectntfs" = "true", "refuses more file names";
    core_quotepath: "core.quotepath" = "off", "how names are printed";
    core_repositoryformatversion: "core.repositoryformatversion" = "0", "a number every repository has";
    core_safecrlf: "core.safecrlf" = "warn", "a warning about line ends";
    core_sharedrepository: "core.sharedrepository" = "group", "file permissions";
    core_sparsecheckout: "core.sparsecheckout" = "true", "which files are in the work tree";
    core_sparsecheckoutcone: "core.sparsecheckoutcone" = "true", "how that list is read";
    core_splitindex: "core.splitindex" = "true", "how git stores its index";
    core_symlinks: "core.symlinks" = "false", "a fact about the file system, written by init";
    core_trustctime: "core.trustctime" = "false", "which file facts git compares";
    core_untrackedcache: "core.untrackedcache" = "true", "a cache inside git's index";
    core_whitespace: "core.whitespace" = "trailing-space", "what a difference marks as wrong";
    extensions_compatobjectformat: "extensions.compatobjectformat" = "sha256", "one of two names of a hash";
    extensions_noop: "extensions.noop" = "x", "does nothing, by definition";
    extensions_objectformat: "extensions.objectformat" = "sha1", "one of two names of a hash";
    extensions_partialclone: "extensions.partialclone" = "origin", "the name of a remote; fetching what is missing is switched off";
    extensions_preciousobjects: "extensions.preciousobjects" = "true", "forbids deleting objects";
    extensions_refstorage: "extensions.refstorage" = "files", "one of two names of git's own formats";
    extensions_relativeworktrees: "extensions.relativeworktrees" = "true", "how paths in worktree files are written";
    extensions_worktreeconfig: "extensions.worktreeconfig" = "true", "switches on config.worktree, which is judged as well";
    remote_origin_url: "remote.origin.url" = "https://example.com/a.git", "an address git reaches by its own means";
    remote_origin_pushurl: "remote.origin.pushurl" = "git@example.com:a/b.git", "an address git reaches by its own means";
    remote_origin_fetch: "remote.origin.fetch" = "+refs/heads/*:refs/remotes/origin/*", "which refs a fetch writes";
    remote_origin_prunetags: "remote.origin.prunetags" = "false", "off, so a fetch deletes no tag";
    remote_origin_followremotehead: "remote.origin.followremotehead" = "create", "one symbolic ref below refs/remotes";
    remote_origin_gh_resolved: "remote.origin.gh-resolved" = "base", "a note of GitHub's command line; git does not read it";
    remote_origin_mirror: "remote.origin.mirror" = "false", "only pushes read it";
    remote_origin_partialclonefilter: "remote.origin.partialclonefilter" = "blob:none", "a word sent to the server";
    remote_origin_promisor: "remote.origin.promisor" = "true", "says objects may be missing; fetching them is switched off";
    remote_origin_prune: "remote.origin.prune" = "true", "a fetch forgets branches that are gone from the remote";
    remote_origin_push: "remote.origin.push" = "refs/heads/main", "only pushes read it";
    remote_origin_skipdefaultupdate: "remote.origin.skipdefaultupdate" = "true", "leaves a remote out of an update of all";
    remote_origin_skipfetchall: "remote.origin.skipfetchall" = "true", "leaves a remote out of an update of all";
    remote_origin_tagopt: "remote.origin.tagopt" = "--no-tags", "whether tags are fetched; the command line decides it";
    remote_pushdefault: "remote.pushdefault" = "origin", "only pushes read it";
    branch_main_description: "branch.main.description" = "words", "words";
    branch_main_merge: "branch.main.merge" = "refs/heads/main", "the name of a ref";
    branch_main_pushremote: "branch.main.pushremote" = "origin", "only pushes read it";
    branch_main_rebase: "branch.main.rebase" = "true", "only pulls read it";
    branch_main_remote: "branch.main.remote" = "origin", "the name of a remote; a fetch checks it before use";
    branch_main_gh_merge_base: "branch.main.gh-merge-base" = "main", "a note of GitHub's command line; git does not read it";
    branch_main_github_pr_owner_number: "branch.main.github-pr-owner-number" = "a#b#1", "a note of an editor; git does not read it";
    branch_main_vscode_merge_base: "branch.main.vscode-merge-base" = "origin/main", "a note of an editor; git does not read it";
    branch_autosetupmerge: "branch.autosetupmerge" = "always", "what a new branch follows";
    branch_autosetuprebase: "branch.autosetuprebase" = "always", "what a new branch does on a pull";
    branch_sort: "branch.sort" = "-committerdate", "an order of a list";
    user_email: "user.email" = "a@example.com", "text for commits";
    user_name: "user.name" = "A Person", "text for commits";
    user_signingkey: "user.signingkey" = "ABCDEF", "names a key; the program that signs is another key, which is not plain";
    user_useconfigonly: "user.useconfigonly" = "true", "no guessing of a name";
    author_email: "author.email" = "a@example.com", "text for commits";
    author_name: "author.name" = "A Person", "text for commits";
    committer_email: "committer.email" = "a@example.com", "text for commits";
    committer_name: "committer.name" = "A Person", "text for commits";
    commit_cleanup: "commit.cleanup" = "scissors", "how a message is tidied";
    commit_gpgsign: "commit.gpgsign" = "true", "signs when a commit is made, and no run makes one";
    commit_status: "commit.status" = "false", "what the message editor shows";
    commit_verbose: "commit.verbose" = "true", "what the message editor shows";
    tag_gpgsign: "tag.gpgsign" = "true", "signs when a tag is made, and no run makes one";
    tag_sort: "tag.sort" = "version:refname", "an order of a list";
    init_defaultbranch: "init.defaultbranch" = "main", "only init reads it";
    i18n_commitencoding: "i18n.commitencoding" = "UTF-8", "the name of a text encoding";
    i18n_logoutputencoding: "i18n.logoutputencoding" = "UTF-8", "the name of a text encoding";
    submodule_part_url: "submodule.part.url" = "https://example.com/part.git", "an address no run contacts";
    submodule_part_active: "submodule.part.active" = "true", "whether a submodule counts";
    submodule_part_branch: "submodule.part.branch" = "main", "the name of a branch";
    submodule_part_ignore: "submodule.part.ignore" = "dirty", "less is looked at; every run ignores submodules anyway";
    submodule_part_shallow: "submodule.part.shallow" = "true", "how much history is cloned";
    submodule_part_update: "submodule.part.update" = "rebase", "one of git's own words, not a command line";
    submodule_active: "submodule.active" = ".", "which submodules count";
    pull_ff: "pull.ff" = "only", "only pulls read it";
    pull_rebase: "pull.rebase" = "true", "only pulls read it";
    push_autosetupremote: "push.autosetupremote" = "true", "only pushes read it";
    push_default: "push.default" = "current", "only pushes read it";
    push_followtags: "push.followtags" = "true", "only pushes read it";
    push_useforceifincludes: "push.useforceifincludes" = "true", "only pushes read it";
    fetch_fsckobjects: "fetch.fsckobjects" = "true", "git's own check of what arrives";
    fetch_parallel: "fetch.parallel" = "4", "a number";
    fetch_prune: "fetch.prune" = "true", "a fetch forgets branches that are gone from the remote";
    fetch_prunetags: "fetch.prunetags" = "false", "off, so a fetch deletes no tag";
    merge_conflictstyle: "merge.conflictstyle" = "zdiff3", "how a conflict is written";
    merge_ff: "merge.ff" = "false", "only merges read it";
    merge_log: "merge.log" = "true", "only merges read it";
    merge_renamelimit: "merge.renamelimit" = "100", "a number";
    merge_renames: "merge.renames" = "true", "only merges read it";
    merge_stat: "merge.stat" = "true", "only merges read it";
    rebase_autosquash: "rebase.autosquash" = "true", "only rebases read it";
    rebase_autostash: "rebase.autostash" = "true", "only rebases read it";
    rebase_updaterefs: "rebase.updaterefs" = "true", "only rebases read it";
    rerere_autoupdate: "rerere.autoupdate" = "true", "only merges read it";
    rerere_enabled: "rerere.enabled" = "true", "only merges read it";
    checkout_defaultremote: "checkout.defaultremote" = "origin", "only checkouts read it";
    checkout_guess: "checkout.guess" = "false", "only checkouts read it";
    worktree_guessremote: "worktree.guessremote" = "true", "only new worktrees read it";
    worktree_userelativepaths: "worktree.userelativepaths" = "true", "only new worktrees read it";
    diff_algorithm: "diff.algorithm" = "histogram", "a name of git's own method";
    diff_colormoved: "diff.colormoved" = "zebra", "colours";
    diff_context: "diff.context" = "5", "a number";
    diff_ignoresubmodules: "diff.ignoresubmodules" = "all", "less is looked at";
    diff_interhunkcontext: "diff.interhunkcontext" = "2", "a number";
    diff_mnemonicprefix: "diff.mnemonicprefix" = "true", "letters in front of names";
    diff_noprefix: "diff.noprefix" = "true", "letters in front of names";
    diff_renamelimit: "diff.renamelimit" = "100", "a number";
    diff_renames: "diff.renames" = "copies", "whether renames are looked for";
    diff_submodule: "diff.submodule" = "log", "how a submodule's difference is shown; no run shows one";
    diff_wserrorhighlight: "diff.wserrorhighlight" = "all", "colours";
    status_aheadbehind: "status.aheadbehind" = "false", "whether commits are counted";
    status_branch: "status.branch" = "true", "what the short form shows";
    status_relativepaths: "status.relativepaths" = "false", "how paths are shown to a person";
    status_renamelimit: "status.renamelimit" = "100", "a number";
    status_renames: "status.renames" = "true", "whether renames are looked for";
    status_short: "status.short" = "true", "the form for a person; the command line decides it";
    status_showstash: "status.showstash" = "true", "what is shown; the command line decides it";
    status_showuntrackedfiles: "status.showuntrackedfiles" = "no", "how much is listed";
    log_abbrevcommit: "log.abbrevcommit" = "true", "how names are shown; the format decides it";
    log_date: "log.date" = "iso", "how dates are shown; the format decides it";
    log_decorate: "log.decorate" = "short", "names beside commits; the command line switches it off";
    log_mailmap: "log.mailmap" = "false", "whether git's own list of names is used";
    log_showroot: "log.showroot" = "true", "how the first commit is shown";
    apply_whitespace: "apply.whitespace" = "fix", "only apply reads it";
    color_branch: "color.branch" = "auto", "colours";
    color_diff: "color.diff" = "auto", "colours";
    color_interactive: "color.interactive" = "auto", "colours";
    color_status: "color.status" = "always", "colours";
    color_ui: "color.ui" = "auto", "colours";
    color_branch_current: "color.branch.current" = "yellow reverse", "a colour";
    color_branch_local: "color.branch.local" = "yellow", "a colour";
    color_branch_plain: "color.branch.plain" = "normal", "a colour";
    color_branch_remote: "color.branch.remote" = "green", "a colour";
    color_branch_upstream: "color.branch.upstream" = "blue", "a colour";
    color_diff_commit: "color.diff.commit" = "yellow", "a colour";
    color_diff_context: "color.diff.context" = "normal", "a colour";
    color_diff_frag: "color.diff.frag" = "magenta", "a colour";
    color_diff_func: "color.diff.func" = "magenta", "a colour";
    color_diff_meta: "color.diff.meta" = "yellow bold", "a colour";
    color_diff_new: "color.diff.new" = "green", "a colour";
    color_diff_old: "color.diff.old" = "red", "a colour";
    color_diff_plain: "color.diff.plain" = "normal", "a colour";
    color_diff_whitespace: "color.diff.whitespace" = "red reverse", "a colour";
    color_status_added: "color.status.added" = "green", "a colour";
    color_status_branch: "color.status.branch" = "cyan", "a colour";
    color_status_changed: "color.status.changed" = "red", "a colour";
    color_status_header: "color.status.header" = "white", "a colour";
    color_status_nobranch: "color.status.nobranch" = "red", "a colour";
    color_status_unmerged: "color.status.unmerged" = "red", "a colour";
    color_status_untracked: "color.status.untracked" = "cyan", "a colour";
    color_status_updated: "color.status.updated" = "green", "a colour";
    advice_addignoredfile: "advice.addignoredfile" = "false", "a hint that is shown or not";
    advice_detachedhead: "advice.detachedhead" = "false", "a hint that is shown or not";
    advice_diverging: "advice.diverging" = "false", "a hint that is shown or not";
    advice_skippedcherrypicks: "advice.skippedcherrypicks" = "false", "a hint that is shown or not";
    advice_statushints: "advice.statushints" = "false", "a hint that is shown or not";
    gc_auto: "gc.auto" = "0", "when upkeep starts; no run starts it";
    gc_autodetach: "gc.autodetach" = "false", "how upkeep runs; no run starts it";
    gc_pruneexpire: "gc.pruneexpire" = "now", "an age, read by upkeep only";
    gc_reflogexpire: "gc.reflogexpire" = "never", "an age, read by upkeep only";
    gc_reflogexpireunreachable: "gc.reflogexpireunreachable" = "never", "an age, read by upkeep only";
    maintenance_auto: "maintenance.auto" = "false", "when upkeep starts; no run starts it";
    maintenance_strategy: "maintenance.strategy" = "incremental", "a name of git's own plan for upkeep";
    index_skiphash: "index.skiphash" = "true", "how git writes its index";
    index_sparse: "index.sparse" = "true", "how git writes its index";
    index_threads: "index.threads" = "true", "threads of git itself";
    index_version: "index.version" = "4", "how git writes its index";
    feature_manyfiles: "feature.manyfiles" = "true", "switches on three index settings that are plain themselves";
    transfer_fsckobjects: "transfer.fsckobjects" = "true", "git's own check of what arrives";
    receive_denycurrentbranch: "receive.denycurrentbranch" = "updateInstead", "only the receiving side of a push reads it";
    receive_denydeletes: "receive.denydeletes" = "true", "only the receiving side of a push reads it";
    receive_denynonfastforwards: "receive.denynonfastforwards" = "true", "only the receiving side of a push reads it";
    receive_fsckobjects: "receive.fsckobjects" = "true", "only the receiving side of a push reads it";
    filter_lfs_clean: "filter.lfs.clean" = "git-lfs clean -- %f", "Git LFS's own line, found on the run's own PATH";
    filter_lfs_smudge: "filter.lfs.smudge" = "git-lfs smudge -- %f", "Git LFS's own line, found on the run's own PATH";
    filter_lfs_process: "filter.lfs.process" = "git-lfs filter-process", "Git LFS's own line, found on the run's own PATH";
    filter_lfs_required: "filter.lfs.required" = "true", "makes a failing filter an error";
    lfs_repositoryformatversion: "lfs.repositoryformatversion" = "0", "a number Git LFS writes";
    lfs_url_access: "lfs.https://example.com/a.git/info/lfs.access" = "basic", "a way of signing in, noted by Git LFS";
    lfs_url_locksverify: "lfs.https://example.com/a.git/info/lfs.locksverify" = "true", "only pushes read it";
    gui_geometry: "gui.geometry" = "800x600+0+0 200 200", "the size of a window";
    gui_wmstate: "gui.wmstate" = "normal", "the state of a window";
}
