use std::io::{BufRead, IsTerminal, Read};
use std::path::Path;

use zeroize::Zeroizing;

pub fn read_key_input(args: &[String], file_flag: &str) -> Result<Zeroizing<String>, String> {
    if args
        .iter()
        .any(|arg| arg == "--secret" || arg == "--org-key")
    {
        return Err(
            "raw key arguments are unsupported; use a private key file or stdin".to_owned(),
        );
    }
    let mut bytes = Zeroizing::new(Vec::new());
    if let Some(path) = input_path(args, file_flag)? {
        read_private_file(path, &mut bytes, 66)?;
    } else {
        std::io::stdin()
            .lock()
            .take(67)
            .read_until(b'\n', &mut bytes)
            .map_err(|_| "could not read key from stdin".to_owned())?;
    }
    if bytes.len() > 66 {
        return Err("key must be 64 hex characters".to_owned());
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| "key must be 64 hex characters".to_owned())?
        .trim_end_matches(['\r', '\n']);
    if text.len() != 64 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("key must be 64 hex characters".to_owned());
    }
    Ok(Zeroizing::new(text.to_owned()))
}

pub fn read_seal_plaintext(args: &[String]) -> Result<Zeroizing<Vec<u8>>, String> {
    if args.iter().any(|arg| arg == "--text") {
        return Err(
            "plaintext arguments are unsupported; use --text-file or --text-stdin".to_owned(),
        );
    }
    let limit = org::model::MAX_PLAINTEXT_BYTES;
    let mut bytes = Zeroizing::new(Vec::new());
    if let Some(path) = input_path(args, "--text-file")? {
        read_private_file(path, &mut bytes, limit)?;
    } else {
        std::io::stdin()
            .lock()
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "could not read plaintext from stdin".to_owned())?;
    }
    if bytes.len() > limit {
        return Err("plaintext exceeds size bound".to_owned());
    }
    Ok(bytes)
}

fn input_path<'a>(args: &'a [String], file_flag: &str) -> Result<Option<&'a Path>, String> {
    let stdin_flag = file_flag.replace("-file", "-stdin");
    let mut selectors = args
        .iter()
        .enumerate()
        .filter(|(_, arg)| arg.as_str() == file_flag || *arg == &stdin_flag);
    let invalid = || format!("use exactly one of {file_flag} <path> or {stdin_flag}");
    let (index, selector) = selectors.next().ok_or_else(&invalid)?;
    if selectors.next().is_some() {
        return Err(invalid());
    }
    if selector.as_str() == file_flag {
        return args
            .get(index + 1)
            .filter(|path| !path.is_empty() && !path.starts_with("--"))
            .map(|path| Some(Path::new(path)))
            .ok_or_else(invalid);
    }
    if args
        .iter()
        .filter(|arg| {
            matches!(
                arg.as_str(),
                "--secret-stdin" | "--org-key-stdin" | "--text-stdin"
            )
        })
        .count()
        != 1
    {
        return Err(
            "only one input may come from stdin; use private files for the others".to_owned(),
        );
    }
    if std::io::stdin().is_terminal() {
        return Err(
            "stdin requires a pipe or redirection; use a private file for interactive input"
                .to_owned(),
        );
    }
    Ok(None)
}

#[cfg(unix)]
fn read_private_file(path: &Path, bytes: &mut Vec<u8>, limit: usize) -> Result<(), String> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let flags = i32::try_from((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits())
        .map_err(|_| "private input file flags are unavailable".to_owned())?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)
        .map_err(|_| "cannot open private input file".to_owned())?;
    let metadata = file
        .metadata()
        .map_err(|_| "cannot inspect private input file".to_owned())?;
    if !metadata.is_file()
        || metadata.uid() != ipc_transport::platform::unix::current_uid()
        || metadata.nlink() != 1
        || !matches!(metadata.mode() & 0o7777, 0o600 | 0o400)
    {
        return Err(
            "input file must be a private regular file owned by this user (mode 0600 or 0400)"
                .to_owned(),
        );
    }
    if metadata.len() > limit as u64 {
        return Err("private input file exceeds size bound".to_owned());
    }
    file.take(limit as u64 + 1)
        .read_to_end(bytes)
        .map_err(|_| "cannot read private input file".to_owned())?;
    Ok(())
}

#[cfg(not(unix))]
fn read_private_file(_: &Path, _: &mut Vec<u8>, _: usize) -> Result<(), String> {
    Err("private input file admission is unavailable on this platform".to_owned())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::{symlink, OpenOptionsExt, PermissionsExt};

    #[test]
    fn sealing_plaintext_requires_private_input_and_preserves_raw_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("payload");
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        let payload = b"fixture\0\n\xff";
        file.write_all(payload).unwrap();
        let args = ["--text-file".to_owned(), path.to_str().unwrap().to_owned()];
        assert_eq!(&**read_seal_plaintext(&args).unwrap(), payload);
        assert!(read_seal_plaintext(&["--text".to_owned(), "fixture".to_owned()]).is_err());
        assert!(
            read_seal_plaintext(&["--text-stdin".to_owned(), "--secret-stdin".to_owned()]).is_err()
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_seal_plaintext(&args).is_err());
    }

    #[test]
    fn reads_private_keys_and_refuses_exposed_or_malformed_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        let marker = "ab".repeat(32);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        writeln!(file, "{marker}").unwrap();
        let args = vec![
            "--secret-file".to_owned(),
            path.to_string_lossy().into_owned(),
        ];
        assert!(!args.iter().any(|arg| arg.contains(&marker)));
        assert_eq!(&*read_key_input(&args, "--secret-file").unwrap(), &marker);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_key_input(&args, "--secret-file").is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        file.set_len(1024).unwrap();
        assert!(read_key_input(&args, "--secret-file").is_err());
        let link = dir.path().join("link");
        symlink(&path, &link).unwrap();
        assert!(read_key_input(
            &[
                "--secret-file".to_owned(),
                link.to_string_lossy().into_owned()
            ],
            "--secret-file"
        )
        .is_err());
        assert!(read_key_input(&["--secret".to_owned(), marker.clone()], "--secret-file").is_err());
        assert!(read_key_input(
            &["--secret-stdin".to_owned(), "--org-key-stdin".to_owned()],
            "--secret-file"
        )
        .is_err());
    }
}
