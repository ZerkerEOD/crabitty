# A copy of a user's fish configuration, reduced to what draws the prompt
# (direnv, zoxide, aliases, abbreviations and the agent socket removed).
if status is-interactive
    # Starship custom prompt
    starship init fish | source

    # Prompt mark for jumping between prompts
    function mark_prompt_start --on-event fish_prompt
        echo -en "\e]133;A\e\\"
	printf '\e[2 q'
    end
end
