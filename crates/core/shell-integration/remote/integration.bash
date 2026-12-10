# shellcheck shell=bash
# Command marks for bash on a host reached over ssh.
#
# The terminal sends this text as part of the one command on the ssh line
# (crates/core/src/remote_marks.rs); nothing is written on the host. bash
# reads it from a pipe with `--rcfile /dev/fd/3 -i`, so it runs in place of
# ~/.bashrc in an interactive non-login shell. It first reads what an
# interactive login shell reads (bash manual, "Bash Startup Files"), then
# adds the marks and the folder report, and nothing else:
#
#   OSC 133 ; A   prompt start        (in PS1)
#   OSC 133 ; B   command input start (end of PS1)
#   OSC 133 ; C   command output start (PS0 in bash 4.4 and later; before
#                 that a DEBUG trap, when no other DEBUG trap is set)
#   OSC 133 ; D ; status   command end (PROMPT_COMMAND)
#   OSC 7 ; file://host/path   the working folder (PROMPT_COMMAND)
#
# No variable of the terminal is read and none is exported. Names are
# neutral. Every expansion is quoted. A line that starts with `#` (after
# blanks) and an empty line are removed before the text is sent, so no
# comment may follow code on the same line.

# A login shell reads ~/.bash_logout when it ends; this one is not a login
# shell, so the file is read from an EXIT trap. It is set before the
# person's files run, so an EXIT trap of their own takes its place.
builtin trap '[[ -r "$HOME/.bash_logout" ]] && builtin source "$HOME/.bash_logout"' EXIT

if [[ -r /etc/profile ]]; then
  builtin source /etc/profile
fi
for __mark_f in "$HOME/.bash_profile" "$HOME/.bash_login" "$HOME/.profile"; do
  if [[ -r "$__mark_f" ]]; then
    builtin source "$__mark_f"
    break
  fi
done
builtin unset __mark_f

if [[ $- == *i* ]] && ! builtin declare -F __mark_precmd >/dev/null; then
  __mark_prompted=
  __mark_waiting=

  # OSC 7 with the path percent-encoded (RFC 3986 section 2.1; RFC 8089).
  __mark_osc7() {
    builtin local LC_ALL=C
    builtin local p="$PWD" out="" c n i
    for (( i = 0; i < ${#p}; i++ )); do
      c="${p:i:1}"
      case "$c" in
        [a-zA-Z0-9/._~-]) out="$out$c" ;;
        *)
          builtin printf -v n '%d' "'$c"
          builtin printf -v c '%%%02X' "$(( n & 255 ))"
          out="$out$c"
          ;;
      esac
    done
    builtin printf '\e]7;file://%s%s\a' "${HOSTNAME-}" "$out"
  }

  # First in PROMPT_COMMAND: the previous command's status and the folder.
  __mark_precmd() {
    builtin local s=$?
    __mark_waiting=
    if [[ -n "$__mark_prompted" ]]; then
      builtin printf '\e]133;D;%s\a' "$s"
    fi
    __mark_prompted=1
    __mark_osc7
    return "$s"
  }

  # Last in PROMPT_COMMAND: prompt themes may have rebuilt PS1 by then.
  __mark_prompt() {
    builtin local s=$?
    if [[ "$PS1" != *'\e]133;A\a'* ]]; then
      PS1='\[\e]133;A\a\]'"$PS1"'\[\e]133;B\a\]'
    fi
    if (( BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] >= 404 )) && [[ "${PS0-}" != *'\e]133;C\a'* ]]; then
      PS0="${PS0-}"'\e]133;C\a'
    fi
    __mark_waiting=1
    return "$s"
  }

  # Before 4.4: the first command after a prompt writes the output mark.
  __mark_debug() {
    [[ -n "$__mark_waiting" && -z "${COMP_LINE-}" ]] || return 0
    case "$BASH_COMMAND" in
      __mark_precmd* | __mark_prompt*) return 0 ;;
    esac
    __mark_waiting=
    builtin printf '\e]133;C\a'
  }
  if (( BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] < 404 )) && [[ -z "$(builtin trap -p DEBUG)" && -z "${__bp_imported-}" ]]; then
    builtin trap '__mark_debug' DEBUG
  fi

  # The array form of PROMPT_COMMAND (bash 5.1 and later) or a string.
  if [[ "$(builtin declare -p PROMPT_COMMAND 2>/dev/null)" == "declare -a"* ]]; then
    PROMPT_COMMAND=(__mark_precmd "${PROMPT_COMMAND[@]}" __mark_prompt)
  else
    # shellcheck disable=SC2128,SC2178
    PROMPT_COMMAND="__mark_precmd${PROMPT_COMMAND:+$'\n'$PROMPT_COMMAND}"$'\n'"__mark_prompt"
  fi
fi

# The pipe this text came from.
builtin exec 3<&-
