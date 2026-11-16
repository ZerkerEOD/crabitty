//! `sign FILE --key SECRET_KEY [--out SIG]` (spec 7.4): signs a package
//! in minisign's pre-hashed format with the statement
//! (`<context> id=<id> version=<version>`, read from the package's own
//! manifest) as the trusted comment. The key is an unencrypted minisign
//! secret key file (`minisign -G -W`); password-protected keys are refused.
//! Writes `FILE.minisig` unless `--out`. The same signature can be made
//! with `minisign -S -H -t "<statement>"`.

use std::process::ExitCode;

use hermitty_plugin_package::fsutil::{read_capped, write_atomic};
use hermitty_plugin_package::installer::sig_path;
use hermitty_plugin_package::sign::{SecretKey, sign_package};
use hermitty_plugin_package::store::limits;

use super::{Args, Outcome};

pub fn run(args: &[String]) -> Outcome {
    let a = Args::parse(args, &["key", "out"], &[])?;
    let ([file], Some(key)) = (a.pos.as_slice(), a.value("key")) else {
        return Err("usage: sign FILE --key SECRET_KEY [--out SIG]".into());
    };
    let path = std::path::Path::new(file);
    let bytes = read_capped(path, limits::MAX_ARCHIVE)
        .map_err(|e| format!("{file}: {e}"))?
        .ok_or_else(|| format!("{file}: no such file"))?;
    let key_text = read_capped(std::path::Path::new(key), 4096)
        .map_err(|e| format!("{key}: {e}"))?
        .ok_or_else(|| format!("{key}: no such file"))?;
    let sk = SecretKey::parse(&String::from_utf8_lossy(&key_text)).map_err(|e| e.to_string())?;
    let sig = sign_package(&bytes, &sk).map_err(|e| e.to_string())?;
    let out = a
        .value("out")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| sig_path(path));
    write_atomic(&out, sig.as_bytes()).map_err(|e| format!("{}: {e}", out.display()))?;
    let comment = sig
        .lines()
        .find_map(|l| l.strip_prefix("trusted comment: "))
        .unwrap_or("");
    println!(
        "wrote {} ({comment}; key {})",
        out.display(),
        sk.public_key()
    );
    Ok(ExitCode::SUCCESS)
}
