# Command marks for fish on a host reached over ssh.
#
# The terminal sends this text as part of the one command on the ssh line
# (crates/core/src/remote_marks.rs); nothing is written on the host. fish
# is started as a login shell with this text as `--init-command`, which
# runs after fish has read its configuration (fish(1)).
#
# fish 4.0 and later write the marks and the folder report themselves
# (feature flag `mark-prompt`); then this text adds nothing, so nothing is
# written twice. Older fish gets them here, and nothing else:
#
#   OSC 133 ; A / B   prompt start, command input start
#   OSC 133 ; C       command output start (fish_preexec)
#   OSC 133 ; D ; status   command end (fish_postexec)
#   OSC 7 ; file://host/path   the working folder (fish_prompt)
#
# No variable of the terminal is read and none is set. Names are neutral.
# A line that starts with `#` (after blanks) and an empty line are removed
# before the text is sent.

if status is-interactive; and not functions -q __mark_preexec
  # `status test-feature` returns 0 for a flag that is on, 1 for one that
  # is off and 2 for a flag this fish does not know.
  status test-feature mark-prompt 2>/dev/null
  if test $status -ne 0
    function __mark_osc7 --on-event fish_prompt
      printf '\e]7;file://%s%s\a' $hostname (string escape --style=url -- $PWD)
    end

    function __mark_prompt_start --on-event fish_prompt
      printf '\e]133;A\a'
    end

    function __mark_preexec --on-event fish_preexec
      printf '\e]133;C\a'
    end

    function __mark_postexec --on-event fish_postexec
      printf '\e]133;D;%s\a' $status
    end

    # B goes after the prompt's own text: the prompt function is wrapped
    # the first time a prompt is drawn.
    function __mark_wrap_prompt --on-event fish_prompt
      functions -e __mark_wrap_prompt
      if functions -q fish_prompt; and not functions -q __mark_user_prompt
        functions -c fish_prompt __mark_user_prompt
        function fish_prompt
          __mark_user_prompt
          printf '\e]133;B\a'
        end
      end
    end
  end
end
