//! Writes the generated brand files (`docs/specs/mobile.md` 19.2, 19.3).
//!
//! ```text
//! brand-gen mobile <mobile-repo-root>   # Gradle properties, Android values, iOS xcconfig
//! brand-gen uniffi <workspace-root>     # crates/mobile-{core,push}/uniffi.toml
//! brand-gen mobile-repo-name            # the sibling mobile repository's name
//! ```
//! Run by `scripts/mobile/brand-gen.sh` and `scripts/mobile/bindgen.sh`.

use std::path::Path;
use std::process::ExitCode;

use crabitty_brand::generate::{GeneratedFile, UniffiCrate, mobile_files, uniffi_toml};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.as_slice() == ["mobile-repo-name"] {
        println!("{}", crabitty_brand::generate::mobile_repo_name());
        return ExitCode::SUCCESS;
    }
    let (files, root) = match args.as_slice() {
        [kind, root] if kind == "mobile" => (mobile_files(), root),
        [kind, root] if kind == "uniffi" => (
            vec![
                uniffi_toml(UniffiCrate::Core),
                uniffi_toml(UniffiCrate::Push),
            ],
            root,
        ),
        _ => {
            eprintln!("usage: brand-gen (mobile|uniffi) <root>");
            return ExitCode::from(2);
        }
    };
    for f in &files {
        if let Err(e) = write(Path::new(root), f) {
            eprintln!("brand-gen: {}: {e}", f.path);
            return ExitCode::FAILURE;
        }
        println!("{}", f.path);
    }
    ExitCode::SUCCESS
}

fn write(root: &Path, f: &GeneratedFile) -> std::io::Result<()> {
    let path = root.join(&f.path);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, &f.contents)
}
