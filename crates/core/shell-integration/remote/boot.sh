# The small program that starts the person's login shell with the command
# marks on a host reached over ssh (crates/core/src/remote_marks.rs).
#
# It runs as `/bin/sh -c '<this text>' sh '<bash>' '<zsh>' '<fish>'`, where
# the three arguments are the scripts in this folder, encoded for the
# format of `printf` (`\ooo` octal escapes and `%%`). POSIX sh only: it
# runs in dash, busybox sh, bash as sh and the sh of FreeBSD and macOS.
#
# The text is sent as one line: a line that starts with `#` (after blanks)
# and an empty line are removed, the blanks that start a line are removed,
# and the lines are joined with one space. So every line ends where a
# space may follow (after `;`, `;;`, `then`, `in`, `)` or `|`), and the
# text holds no single quote, no `!`, and no backslash that is not followed
# by three octal digits.
#
# The login shell is picked by the base name of $SHELL (sshd sets it):
#
# - bash 4 or later: the script comes from a pipe as `--rcfile /dev/fd/3`
#   and the terminal is given back as standard input. bash before 4.0 reads
#   a pipe given as its startup file as empty, and a system without
#   /dev/fd cannot name the pipe: those get the plain login shell.
# - zsh: an interactive login shell with the line editor off reads its own
#   startup files, then one line from a pipe that runs the script (read
#   from a second pipe on fd 3), gives the terminal back (kept on fd 4),
#   switches the line editor on and clears the prompt it printed meanwhile.
#   The line starts with a space and zsh is started with `histignorespace`,
#   so the line is not kept in its history.
# - fish: the script as `--init-command` of a login shell.
#
# Any other shell, or one that cannot be run: `exec "$SHELL" -l`, the
# login the person would have had.
n=${SHELL:-/bin/sh};
n=${n##*/};
if [ -x "${SHELL:-}" ]; then
  case $n in
  bash)
    case $(LC_ALL=C "$SHELL" --version 2>/dev/null) in
    *"version "[4-9].*|*"version "[1-9][0-9].*)
      if [ -r /dev/fd/3 ] 3</dev/null; then
        s=$(printf "$1");
        exec 4<&0;
        printf %s "$s" | { exec "$SHELL" --rcfile /dev/fd/3 -i 3<&0 0<&4 4<&-; };
        exit;
      fi;;
    esac;;
  zsh)
    s=$(printf "$2");
    exec 4<&0;
    printf %s "$s" | { printf " eval \042\044(cat <&3)\042; exec 0<&4 3<&- 4<&-; setopt zle; printf \042\134r\134033[K\042\012" | "$SHELL" -il +Z -o histignorespace; } 3<&0;
    exit;;
  fish)
    exec "$SHELL" -l -C "$(printf "$3")";;
  esac;
fi;
exec "${SHELL:-/bin/sh}" -l
