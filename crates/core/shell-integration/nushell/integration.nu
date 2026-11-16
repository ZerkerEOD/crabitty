# @NAME@ shell integration for nushell (docs/specs/daily-driver.md section 7).
#
# Passed to nushell with `--execute`, which runs after the startup files
# (nushell book, "Configuration": startup order). Nushell writes the prompt
# marks (OSC 133 A, B, C and D with the exit status) and the OSC 7 directory
# report itself when these settings are on; they are turned on for this
# session only and nothing else is changed.
$env.config.shell_integration.osc133 = true
$env.config.shell_integration.osc7 = true
