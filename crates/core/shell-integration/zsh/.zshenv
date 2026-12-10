# @NAME@ shell integration for zsh (docs/specs/daily-driver.md section 7).
#
# The terminal starts zsh with ZDOTDIR pointing at this file's directory,
# so zsh reads this file in place of the user's .zshenv (zsh manual,
# "Startup/Shutdown Files"). The user's ZDOTDIR was saved in
# @PREFIX@_ZSH_ZDOTDIR (absent when the user had none). This file puts it
# back first, so every later startup file (.zprofile, .zshrc, .zlogin) is
# read from the user's own directory, then reads the user's .zshenv, then,
# in interactive shells, adds the prompt marks:
#
#   OSC 133 ; A / B   prompt start and command input start (PS1)
#   OSC 133 ; C       command output start (preexec)
#   OSC 133 ; D ; status   command end (precmd)
#   OSC 7 ; file://host/path   the working directory (precmd)
#   OSC 6133 ; jobs ; token ; entries   the job table (precmd;
#                      docs/specs/background-tasks.md section 7)
#
# With the pane's secret, every OSC 133 mark carries the option
# `k=<secret>` after its letter (after D's status), so the terminal tells
# this shell's marks from those of programs it runs. Programs that do not
# know the option ignore it.
#
# Nothing here evaluates data, writes files or uses the network.

# The job-report secret moves into an unexported shell variable and leaves
# the environment before any startup file runs.
typeset -g __@NAME@_jobs_token="${@PREFIX@_JOBS_TOKEN-}"
builtin unset @PREFIX@_JOBS_TOKEN

# The option that signs a mark: `;k=<secret>`, or empty without a secret
# of the right shape (32 lower-case hex digits).
typeset -g __@NAME@_mk=
if [[ ${#__@NAME@_jobs_token} -eq 32 && "$__@NAME@_jobs_token" != *[^0-9a-f]* ]]; then
    __@NAME@_mk=";k=$__@NAME@_jobs_token"
fi

if [[ -n "${@PREFIX@_ZSH_ZDOTDIR+set}" ]]; then
    ZDOTDIR="${@PREFIX@_ZSH_ZDOTDIR}"
    builtin unset @PREFIX@_ZSH_ZDOTDIR
else
    builtin unset ZDOTDIR
fi

if [[ -o rcs && -f "${ZDOTDIR:-$HOME}/.zshenv" ]]; then
    builtin source "${ZDOTDIR:-$HOME}/.zshenv"
fi

if [[ -o interactive && -z "${__@NAME@_installed-}" ]]; then
    typeset -g __@NAME@_installed=1
    # 0: before the first prompt; 1: at a prompt; 2: a command runs.
    typeset -gi __@NAME@_state=0
    typeset -gi __@NAME@_status=0

    # OSC 7 with the path percent-encoded (RFC 3986 section 2.1; RFC 8089).
    __@NAME@_osc7() {
        builtin emulate -L zsh
        builtin setopt no_multibyte
        builtin local p="$PWD" out="" c n
        builtin local -i i
        for (( i = 1; i <= ${#p}; i++ )); do
            c="${p[i]}"
            if [[ "$c" == [a-zA-Z0-9/._~-] ]]; then
                out+="$c"
            else
                builtin printf -v n '%d' "'$c"
                builtin printf -v c '%%%02X' "$(( n & 255 ))"
                out+="$c"
            fi
        done
        builtin printf '\e]7;file://%s%s\a' "${HOST-}" "$out"
    }

    # Job text for the report: printable ASCII stays, except `%`, `,`, `;`
    # and `:`; every other byte is %XX. Result in REPLY.
    __@NAME@_pct() {
        builtin emulate -L zsh
        builtin setopt no_multibyte
        builtin local s="$1" out="" c n
        builtin local -i i
        for (( i = 1; i <= ${#s}; i++ )); do
            c="${s[i]}"
            if [[ "$c" == [%,\;:] || "$c" != [[:print:]] ]]; then
                builtin printf -v n '%d' "'$c"
                builtin printf -v c '%%%02X' "$(( n & 255 ))"
            fi
            out+="$c"
        done
        REPLY="$out"
    }

    # The job table (docs/specs/background-tasks.md section 7) from the
    # zsh/parameter module's $jobstates and $jobtexts.
    __@NAME@_jobs() {
        builtin emulate -L zsh
        [[ -n "${__@NAME@_jobs_token-}" ]] || return 0
        builtin zmodload -F zsh/parameter +p:jobstates +p:jobtexts 2>/dev/null
        builtin local out="" k st
        for k in ${(onk)jobstates}; do
            case "${jobstates[$k]%%:*}" in
                running) st=r ;;
                suspended) st=s ;;
                done) st=d ;;
                *) continue ;;
            esac
            __@NAME@_pct "${jobtexts[$k]-}"
            out+="${out:+,}$k:$st:$REPLY"
        done
        builtin printf '\e]6133;jobs;%s;%s\a' "$__@NAME@_jobs_token" "$out"
    }

    # First precmd hook: keeps the status before other hooks change it,
    # and keeps our two hooks first and last (prompt themes add their own
    # hooks later, from .zshrc). zsh runs the hooks of the array as it was
    # when the first one started, so after a reorder the marks are missing
    # from the first prompt only.
    __@NAME@_status_hook() {
        __@NAME@_status=$?
        if [[ "${precmd_functions[1]-}" != __@NAME@_status_hook ]]; then
            precmd_functions=(__@NAME@_status_hook ${precmd_functions:#__@NAME@_status_hook})
        fi
        if [[ "${precmd_functions[-1]-}" != __@NAME@_precmd ]]; then
            precmd_functions=(${precmd_functions:#__@NAME@_precmd} __@NAME@_precmd)
        fi
    }

    # Last precmd hook, so prompt themes have built PS1 before the marks go
    # in.
    __@NAME@_precmd() {
        builtin emulate -L zsh
        if (( __@NAME@_state == 2 )); then
            builtin printf '\e]133;D;%s%s\a' "$__@NAME@_status" "$__@NAME@_mk"
        fi
        __@NAME@_state=1
        __@NAME@_osc7
        __@NAME@_jobs
        # Signed marks: a theme's own unsigned ones do not stand for them.
        if [[ "$PS1" != *$'\e]133;A'"$__@NAME@_mk"* ]]; then
            PS1=$'%{\e]133;A'"$__@NAME@_mk"$'\a%}'"$PS1"$'%{\e]133;B'"$__@NAME@_mk"$'\a%}'
        fi
    }

    __@NAME@_preexec() {
        __@NAME@_state=2
        builtin printf '\e]133;C%s\a' "$__@NAME@_mk"
    }

    builtin autoload -Uz add-zsh-hook
    add-zsh-hook precmd __@NAME@_status_hook
    add-zsh-hook precmd __@NAME@_precmd
    add-zsh-hook preexec __@NAME@_preexec
fi
