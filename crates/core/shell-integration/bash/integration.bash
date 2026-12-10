# shellcheck shell=bash
# @NAME@ shell integration for bash (docs/specs/daily-driver.md section 7).
#
# The terminal starts an interactive bash with `--rcfile <this file>`, so
# bash reads this file instead of ~/.bashrc (bash manual, "Invocation" and
# "Bash Startup Files"). This file first reads what bash would have read,
# then adds the prompt marks:
#
#   OSC 133 ; A   prompt start        (in PS1)
#   OSC 133 ; B   command input start (end of PS1)
#   OSC 133 ; C   command output start (PS0 in bash 4.4 and later; before
#                 that a DEBUG trap, when no other DEBUG trap is set)
#   OSC 133 ; D ; status   command end (PROMPT_COMMAND, before the next prompt)
#   OSC 7 ; file://host/path   the working directory (PROMPT_COMMAND)
#   OSC 6133 ; jobs ; token ; entries   the job table (PROMPT_COMMAND;
#                      docs/specs/background-tasks.md section 7)
#
# With the pane's secret, every OSC 133 mark carries the option
# `k=<secret>` after its letter (after D's status), so the terminal tells
# this shell's marks from those of programs it runs. Programs that do not
# know the option ignore it.
#
# Nothing here evaluates data, writes files or uses the network. Every
# expansion is quoted.

# ---------------------------------------------------------------- job token

# The job-report secret moves into an unexported shell variable and leaves
# the environment before anything else runs, so no program started from
# this shell (the user's startup files included) inherits it.
__@NAME@_jobs_token="${@PREFIX@_JOBS_TOKEN-}"
builtin unset @PREFIX@_JOBS_TOKEN

# The option that signs a mark: `;k=<secret>`, or empty without a secret
# of the right shape (32 lower-case hex digits). The prompts below refer
# to it by name, so even an exported PS1 never holds the secret.
__@NAME@_mk=
if [[ ${#__@NAME@_jobs_token} -eq 32 && "$__@NAME@_jobs_token" != *[!0-9a-f]* ]]; then
    __@NAME@_mk=";k=$__@NAME@_jobs_token"
fi

# ---------------------------------------------------------------- startup files

if [[ -n "${@PREFIX@_BASH_LOGIN-}" ]]; then
    builtin unset @PREFIX@_BASH_LOGIN
    # What an interactive login shell reads (bash manual, "Invoked as an
    # interactive login shell"): /etc/profile, then the first readable of
    # ~/.bash_profile, ~/.bash_login and ~/.profile.
    if [[ -r /etc/profile ]]; then
        # shellcheck source=/dev/null
        builtin source /etc/profile
    fi
    for __@NAME@_file in "$HOME/.bash_profile" "$HOME/.bash_login" "$HOME/.profile"; do
        if [[ -r "$__@NAME@_file" ]]; then
            # shellcheck source=/dev/null
            builtin source "$__@NAME@_file"
            break
        fi
    done
    builtin unset __@NAME@_file
else
    # What an interactive non-login shell reads: ~/.bashrc. The system-wide
    # bashrc of distributions that build bash with one (/etc/bash.bashrc on
    # Arch and Debian) is read by bash itself before this file even with
    # --rcfile (observed with bash 5.3 on Arch), so it is not read again.
    if [[ -r "$HOME/.bashrc" ]]; then
        # shellcheck source=/dev/null
        builtin source "$HOME/.bashrc"
    fi
fi

# ---------------------------------------------------------------- marks

# Interactive shells only, once, and bash 3.2 or later (macOS ships 3.2;
# `+=` and `printf -v` came in 3.1). Bash 4.4 and later write the output
# mark from PS0; older ones from a DEBUG trap.
if [[ $- == *i* && -z "${__@NAME@_installed-}" ]] &&
    (( BASH_VERSINFO[0] > 3 || (BASH_VERSINFO[0] == 3 && BASH_VERSINFO[1] >= 2) )); then
    __@NAME@_installed=1
    __@NAME@_prompted=
    __@NAME@_ps0=
    if (( BASH_VERSINFO[0] > 4 || (BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] >= 4) )); then
        __@NAME@_ps0=1
    fi
    # Set while the shell waits at a prompt; the DEBUG trap clears it at
    # the first command that runs after it.
    __@NAME@_waiting=

    # OSC 7 with the path percent-encoded (RFC 3986 section 2.1; RFC 8089):
    # unreserved characters and '/' stay, every other byte is %XX.
    __@NAME@_osc7() {
        builtin local LC_ALL=C
        builtin local path="$PWD" out="" c n i
        for (( i = 0; i < ${#path}; i++ )); do
            c="${path:i:1}"
            case "$c" in
                [a-zA-Z0-9/._~-]) out+="$c" ;;
                *)
                    builtin printf -v n '%d' "'$c"
                    builtin printf -v c '%%%02X' "$(( n & 255 ))"
                    out+="$c"
                    ;;
            esac
        done
        builtin printf '\e]7;file://%s%s\a' "${HOSTNAME-}" "$out"
    }

    # Job text for the report: printable ASCII stays, except the separators
    # `%`, `,`, `;` and `:`; every other byte is %XX. Result in REPLY.
    __@NAME@_pct() {
        builtin local LC_ALL=C
        builtin local s="$1" out="" c n i
        for (( i = 0; i < ${#s}; i++ )); do
            c="${s:i:1}"
            case "$c" in
                [%,\;:] | [![:print:]])
                    builtin printf -v n '%d' "'$c"
                    builtin printf -v c '%%%02X' "$(( n & 255 ))"
                    ;;
            esac
            out+="$c"
        done
        REPLY="$out"
    }

    # The job table (docs/specs/background-tasks.md section 7): `jobs -r`
    # and `jobs -s` give the state without reading the (translated) status
    # word; the number and the text after the status column are used.
    __@NAME@_jobs() {
        [[ -n "${__@NAME@_jobs_token-}" ]] || return 0
        builtin local out="" state line listing
        # No job at all: nothing to list (no subshell).
        if builtin jobs %% >/dev/null 2>&1; then
            for state in r s; do
                listing="$(builtin jobs -"$state" 2>/dev/null)"
                # Line by line without a here-string (older bash writes
                # those to a temporary file).
                while [[ -n "$listing" ]]; do
                    line="${listing%%$'\n'*}"
                    if [[ "$listing" == *$'\n'* ]]; then
                        listing="${listing#*$'\n'}"
                    else
                        listing=""
                    fi
                    if [[ "$line" =~ ^\[([0-9]+)\][-+\ ]?\ *[^\ ]+(\ [^\ ]+)*\ \ +(.*)$ ]]; then
                        __@NAME@_pct "${BASH_REMATCH[3]}"
                        out+="${out:+,}${BASH_REMATCH[1]}:$state:$REPLY"
                    fi
                done
            done
        fi
        builtin printf '\e]6133;jobs;%s;%s\a' "$__@NAME@_jobs_token" "$out"
    }

    # First in PROMPT_COMMAND: reports the previous command's status, the
    # directory and the job table, and hands the status on unchanged.
    __@NAME@_precmd() {
        builtin local status=$?
        __@NAME@_waiting=
        if [[ -n "$__@NAME@_prompted" ]]; then
            builtin printf '\e]133;D;%s%s\a' "$status" "$__@NAME@_mk"
        fi
        __@NAME@_prompted=1
        __@NAME@_osc7
        __@NAME@_jobs
        return "$status"
    }

    # Last in PROMPT_COMMAND: the prompt may have been rebuilt by then
    # (prompt themes set PS1 from PROMPT_COMMAND), so the marks are added
    # again whenever they are missing. Signed marks name the option
    # variable, which the prompt expands when it is shown; a theme's own
    # unsigned marks do not stand for them.
    __@NAME@_prompt() {
        builtin local status=$?
        # The option variable is named, not expanded, here (the prompt
        # expands it when shown).
        # shellcheck disable=SC2016
        if [[ -n "$__@NAME@_mk" ]]; then
            if [[ "$PS1" != *'\e]133;A${__@NAME@_mk}\a'* ]]; then
                PS1='\[\e]133;A${__@NAME@_mk}\a\]'"$PS1"'\[\e]133;B${__@NAME@_mk}\a\]'
            fi
            if [[ -n "$__@NAME@_ps0" && "${PS0-}" != *'\e]133;C${__@NAME@_mk}\a'* ]]; then
                PS0="${PS0-}"'\e]133;C${__@NAME@_mk}\a'
            fi
        else
            if [[ "$PS1" != *'\e]133;A\a'* ]]; then
                PS1='\[\e]133;A\a\]'"$PS1"'\[\e]133;B\a\]'
            fi
            if [[ -n "$__@NAME@_ps0" && "${PS0-}" != *'\e]133;C\a'* ]]; then
                PS0="${PS0-}"'\e]133;C\a'
            fi
        fi
        __@NAME@_waiting=1
        return "$status"
    }

    # Bash before 4.4 has no PS0: the DEBUG trap runs before every simple
    # command, and the first one after a prompt (not one of PROMPT_COMMAND
    # and not a completion's) writes the output mark. Bash keeps `$?`
    # across the trap. Only when no DEBUG trap is set already: a user's own
    # trap (bash-preexec and the like) is never replaced, and then there is
    # no output mark.
    __@NAME@_debug() {
        [[ -n "$__@NAME@_waiting" && -z "${COMP_LINE-}" ]] || return 0
        case "$BASH_COMMAND" in
            __@NAME@_precmd* | __@NAME@_prompt*) return 0 ;;
        esac
        __@NAME@_waiting=
        builtin printf '\e]133;C%s\a' "$__@NAME@_mk"
    }
    # A DEBUG trap set already is seen by `trap -p` (in a command
    # substitution bash prints the shell's own traps), and bash-preexec's
    # by its mark, whichever this bash shows.
    if [[ -z "$__@NAME@_ps0" && -z "$(builtin trap -p DEBUG)" && -z "${__bp_imported-}" ]]; then
        builtin trap '__@NAME@_debug' DEBUG
    fi

    # The array form of PROMPT_COMMAND (bash 5.1+) is told by `declare -p`,
    # which every bash has (the `@a` expansion came in 4.4).
    if [[ "$(builtin declare -p PROMPT_COMMAND 2>/dev/null)" == "declare -a"* ]]; then
        PROMPT_COMMAND=(__@NAME@_precmd "${PROMPT_COMMAND[@]}" __@NAME@_prompt)
    else
        # A string here: the branch above handles the array form (bash 5.1+).
        # shellcheck disable=SC2128,SC2178
        PROMPT_COMMAND="__@NAME@_precmd${PROMPT_COMMAND:+$'\n'$PROMPT_COMMAND}"$'\n'"__@NAME@_prompt"
    fi
fi
