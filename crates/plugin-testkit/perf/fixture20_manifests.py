"""Writes the 20 plugin directories of the start-up fixture (fixture20.sh).

Usage: python3 -I fixture20_manifests.py OUT_DIR COMPONENT.wasm
"""
import os
import shutil
import sys

out, wasm = sys.argv[1], sys.argv[2]
for n in range(1, 21):
    pid = f"dev.fixture.p{n:02d}"
    lines = [
        "manifest = 1",
        f'id = "{pid}"',
        f'name = "Fixture {n:02d}"',
        'version = "1.0.0"',
        'api = "1.0.0-draft.1"',
        'kind = "component"',
        'description = "Start-up fixture plugin (plugins spec 13.2)."',
        'capabilities = ["ui.notify"]',
    ]
    if n <= 4:
        lines += ['priority = "idle"', 'activation = ["onStartupFinished"]']
    lines += ["", "[entry]", 'component = "plugin.wasm"']
    for a in range(1, 17):
        lines += ["", "[[actions]]", f'name = "a{a:02d}"', f'title = "Fixture {n:02d}: Action {a:02d}"',
                  'argument = "optional"']
    settings = [
        ("s1", "bool", "\"true\"", ""),
        ("s2", "integer", "\"5\"", "min = 0\nmax = 10"),
        ("s3", "string", '"\\"label\\""', ""),
        ("s4", "choice", '"\\"a\\""', 'choices = ["a", "b", "c"]'),
        ("s5", "string_list", '"[\\"x\\", \\"y\\"]"', ""),
        ("s6", "string", '"\\"six\\""', ""),
        ("s7", "integer", "\"7\"", ""),
        ("s8", "bool", "\"false\"", ""),
    ]
    for key, typ, default, extra in settings:
        lines += ["", "[[settings]]", f'key = "{key}"', f'type = "{typ}"', f"default = {default}",
                  f'title = "Setting {key}"']
        if extra:
            lines += extra.split("\n")
    for p in range(1, 5):
        lines += ["", "[[panels]]", f'id = "panel{p}"', f'title = "Panel {p}"']
    d = os.path.join(out, f"p{n:02d}")
    os.makedirs(d, exist_ok=True)
    with open(os.path.join(d, "plugin.toml"), "w") as f:
        f.write("\n".join(lines) + "\n")
    shutil.copyfile(wasm, os.path.join(d, "plugin.wasm"))
print("wrote 20 plugin directories to", out)
