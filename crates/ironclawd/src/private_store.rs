use serde::de::DeserializeOwned;
use serde::Serialize;
use std::io::Write;
use std::path::Path;

/// Read a JSON file that is expected to be owner-only. Missing files are an
/// empty store; group/world-readable files are rejected rather than silently
/// trusted.
pub fn read_private_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, String> {
    match path.try_exists() {
        Ok(false) => return Ok(None),
        Ok(true) => {}
        Err(err) => {
            return Err(format!(
                "inspect private store {} failed: {err}",
                path.display()
            ))
        }
    }
    reject_insecure_file_permissions(path)?;
    let bytes = std::fs::read(path)
        .map_err(|err| format!("read private store {} failed: {err}", path.display()))?;
    let value = serde_json::from_slice(&bytes)
        .map_err(|err| format!("decode private store {} failed: {err}", path.display()))?;
    Ok(Some(value))
}

/// Atomically replace a JSON store using a newly-created mode-0600 temporary
/// file. The final rename preserves those permissions on Unix.
pub fn write_private_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| {
            format!(
                "create private store directory {} failed: {err}",
                parent.display()
            )
        })?;
    }
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|err| format!("encode private store {} failed: {err}", path.display()))?;
    let temporary = temporary_path(path);
    let write_result = write_new_private_file(&temporary, &bytes);
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&temporary);
        return Err(err);
    }
    std::fs::rename(&temporary, path).map_err(|err| {
        let _ = std::fs::remove_file(&temporary);
        format!("replace private store {} failed: {err}", path.display())
    })?;
    enforce_owner_only_permissions(path)?;
    Ok(())
}

fn temporary_path(path: &Path) -> std::path::PathBuf {
    let random = rand::random::<u64>();
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("store");
    path.with_file_name(format!(
        ".{file_name}.tmp-{}-{random:016x}",
        std::process::id()
    ))
}

fn write_new_private_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|err| format!("create private store {} failed: {err}", path.display()))?;
    file.write_all(bytes)
        .and_then(|()| file.write_all(b"\n"))
        .and_then(|()| file.sync_all())
        .map_err(|err| format!("write private store {} failed: {err}", path.display()))
}

fn enforce_owner_only_permissions(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(|err| {
            format!(
                "secure private store permissions {} failed: {err}",
                path.display()
            )
        })?;
    }
    Ok(())
}

fn reject_insecure_file_permissions(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)
            .map_err(|err| format!("inspect private store {} failed: {err}", path.display()))?
            .permissions()
            .mode()
            & 0o777;
        if mode & 0o077 != 0 {
            return Err(format!(
                "private store {} has insecure permissions {:o}; run chmod 600 on it",
                path.display(),
                mode
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_json_roundtrip_uses_owner_only_permissions() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("nested").join("secret.json");
        write_private_json(&path, &serde_json::json!({"value": 1})).expect("write");
        let value: serde_json::Value = read_private_json(&path).expect("read").expect("present");
        assert_eq!(value["value"], 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn insecure_private_json_is_rejected() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("secret.json");
        write_private_json(&path, &serde_json::json!({"value": 1})).expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        let result = read_private_json::<serde_json::Value>(&path);
        assert!(result
            .expect_err("must reject")
            .contains("insecure permissions"));
    }
}
