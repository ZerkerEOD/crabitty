# Command marks for zsh on a host reached over ssh.
#
# The terminal sends this text as part of the one command on the ssh line
# (crates/core/src/remote_marks.rs); nothing is written on the host. zsh is
# started as an interactive login shell with the line editor off, reads
# its own startup files in their usual order, then reads one line from a
# pipe that runs this text (read from a second pipe), gives the terminal
# back and switches the line editor on. This text adds the marks and the
# folder report, and nothing else:
#
#   OSC 133 ; A / B   prompt start and command input start (PS1)
#   OSC 133 ; C       command output start (preexec)
#   OSC 133 ; D ; status   command end (precmd)
#   OSC 7 ; file://host/path   the working folder (precmd)
#
# The person's options are left as they are: everything runs in functions
# that start with `emulate -L zsh`. No variable of the terminal is read and
# none is exported. Names are neutral. A line that starts with `#` (after
# blanks) and an empty line are removed before the text is sent, so no
# comment may follow code on the same line (an interactive zsh reads `#`
# as a word unless the person set `interactivecomments`).

() {
  builtin emulate -L zsh
  [[ -o interactive ]] || return 0
  (( ${+functions[__mark_precmd]} )) && return 0
  # 0: before the first prompt; 1: at a prompt; 2: a command runs.
  typeset -gi __mark_state=0 __mark_status=0

  # OSC 7 with the path percent-encoded (RFC 3986 section 2.1; RFC 8089).
  __mark_osc7() {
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

  # First precmd hook: keeps the status, and keeps the two hooks first and
  # last (prompt themes may add theirs later).
  __mark_status_hook() {
    __mark_status=$?
    builtin emulate -L zsh
    if [[ "${precmd_functions[1]-}" != __mark_status_hook ]]; then
      precmd_functions=(__mark_status_hook ${precmd_functions:#__mark_status_hook})
    fi
    if [[ "${precmd_functions[-1]-}" != __mark_precmd ]]; then
      precmd_functions=(${precmd_functions:#__mark_precmd} __mark_precmd)
    fi
  }

  # Last precmd hook: D for the command that ran, the folder, then A and B
  # around the prompt.
  __mark_precmd() {
    builtin emulate -L zsh
    if (( __mark_state == 2 )); then
      builtin printf '\e]133;D;%s\a' "$__mark_status"
    fi
    __mark_state=1
    __mark_osc7
    if [[ "$PS1" != *$'\e]133;A'* ]]; then
      PS1=$'%{\e]133;A\a%}'"$PS1"$'%{\e]133;B\a%}'
    fi
  }

  __mark_preexec() {
    builtin emulate -L zsh
    __mark_state=2
    builtin printf '\e]133;C\a'
  }

  precmd_functions=(__mark_status_hook ${precmd_functions:#__mark_*} __mark_precmd)
  preexec_functions=(${preexec_functions:#__mark_preexec} __mark_preexec)
}
