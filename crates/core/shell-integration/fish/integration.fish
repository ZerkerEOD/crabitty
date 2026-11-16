# @NAME@ shell integration for fish (docs/specs/daily-driver.md section 7).
#
# The terminal prepends this file's data directory to XDG_DATA_DIRS, and
# fish reads fish/vendor_conf.d/*.fish from every data directory at
# startup (fish documentation, "Configuration files"). This snippet:
#
# 1. puts XDG_DATA_DIRS back the way it was (the original value was saved
#    in @PREFIX@_XDG_DATA_DIRS, absent when it was unset), so programs
#    started from fish never see our directory;
# 2. in interactive shells, adds the prompt marks, unless fish already
#    writes them itself (fish 4.0 and later, feature flag `mark-prompt`):
#      OSC 133 ; A / B   prompt start, command input start
#      OSC 133 ; C       command output start (fish_preexec)
#      OSC 133 ; D ; status   command end (fish_postexec)
#      OSC 7 ; file://host/path   the working directory (fish_prompt)
#    (fish 4 also reports the directory with OSC 7 itself)
# 3. in interactive shells, reports the job table at every prompt, also
#    on fish 4 (docs/specs/background-tasks.md section 7):
#      OSC 6133 ; jobs ; token ; entries
#
# Nothing here evaluates data, writes files or uses the network.

# The job-report secret moves into an unexported global variable and
# leaves the environment.
if set -q @PREFIX@_JOBS_TOKEN
    set -g __@NAME@_jobs_token $@PREFIX@_JOBS_TOKEN
    set -e @PREFIX@_JOBS_TOKEN
end

if set -q @PREFIX@_XDG_DATA_DIRS
    set -gx XDG_DATA_DIRS $@PREFIX@_XDG_DATA_DIRS
    set -e @PREFIX@_XDG_DATA_DIRS
else
    set -e XDG_DATA_DIRS
end

if status is-interactive; and not set -q __@NAME@_installed
    set -g __@NAME@_installed 1

    # The job table: `jobs` prints tab-separated rows (job, group, CPU,
    # state, command) after a header; command substitution runs in this
    # process. Text is percent-encoded (`string escape --style=url`), so
    # `%`, `,`, `;`, `:` and every non-ASCII byte are %XX.
    function __@NAME@_jobs --on-event fish_prompt
        set -q __@NAME@_jobs_token; or return
        set -l out
        for line in (jobs 2>/dev/null)
            set -l f (string split \t -- $line)
            test (count $f) -ge 5; or continue
            string match -qr '^[0-9]+$' -- $f[1]; or continue
            set -l st
            switch $f[4]
                case running
                    set st r
                case stopped
                    set st s
                case '*'
                    continue
            end
            set -l text (string join \t -- $f[5..-1] | string escape --style=url)
            set -a out "$f[1]:$st:$text"
        end
        printf '\e]6133;jobs;%s;%s\a' $__@NAME@_jobs_token (string join , -- $out)
    end

    # `status test-feature` returns 0 for a flag that is on, 1 for one that
    # is off and 2 for a flag this fish does not know.
    status test-feature mark-prompt 2>/dev/null
    if test $status -ne 0
        # OSC 7 with the path percent-encoded (RFC 3986 section 2.1;
        # RFC 8089). fish versions that mark prompts report it themselves.
        function __@NAME@_osc7 --on-event fish_prompt
            printf '\e]7;file://%s%s\a' $hostname (string escape --style=url -- $PWD)
        end

        function __@NAME@_prompt_start --on-event fish_prompt
            printf '\e]133;A\a'
        end

        function __@NAME@_preexec --on-event fish_preexec
            printf '\e]133;C\a'
        end

        function __@NAME@_postexec --on-event fish_postexec
            printf '\e]133;D;%s\a' $status
        end

        # B goes after the prompt's own text: the prompt function is wrapped
        # the first time a prompt is drawn (config.fish and autoloaded
        # functions have defined it by then).
        function __@NAME@_wrap_prompt --on-event fish_prompt
            functions -e __@NAME@_wrap_prompt
            if functions -q fish_prompt; and not functions -q __@NAME@_user_prompt
                functions -c fish_prompt __@NAME@_user_prompt
                function fish_prompt
                    __@NAME@_user_prompt
                    printf '\e]133;B\a'
                end
            end
        end
    end
end
