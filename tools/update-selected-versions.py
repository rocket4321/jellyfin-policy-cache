
from datetime import datetime
from pathlib import Path
import shutil
import sys

root = Path.cwd()

support = root / "src/jellyfin_test_support.rs"
jellyfin = root / "src/jellyfin.rs"
playback = root / "src/playback_gate.rs"

old_function = '''pub fn selected_versions() -> Result<Vec<String>, Box<dyn Error + Send + Sync>> {
    let manifest: Manifest = serde_json::from_str(include_str!("../tests/jellyfin/versions.json"))?;

    match std::env::var("JPC_JELLYFIN_VERSION") {
        Ok(selected) => {
            if manifest.targets.iter().any(|target| target.id == selected) {
                Ok(vec![selected])
            } else {
                Err(format!("Unsupported JPC_JELLYFIN_VERSION: {selected}").into())
            }
        }
        Err(std::env::VarError::NotPresent) => Ok(manifest
            .targets
            .into_iter()
            .filter(|target| target.manual)
            .map(|target| target.id)
            .collect()),
        Err(error) => Err(error.into()),
    }
}
'''

new_function = '''pub fn selected_versions(
    selected_version: Option<&str>,
) -> Result<Vec<String>, Box<dyn Error + Send + Sync>> {
    let manifest: Manifest =
        serde_json::from_str(include_str!("../tests/jellyfin/versions.json"))?;

    match selected_version {
        Some(selected) => {
            if manifest.targets.iter().any(|target| target.id == selected) {
                Ok(vec![selected.to_owned()])
            } else {
                Err(format!("Unsupported JPC_JELLYFIN_VERSION: {selected}").into())
            }
        }
        None => Ok(manifest
            .targets
            .into_iter()
            .filter(|target| target.manual)
            .map(|target| target.id)
            .collect()),
    }
}

#[cfg(test)]
mod tests {
    use super::selected_versions;

    #[test]
    fn selected_versions_rejects_unknown_version() {
        let error = selected_versions(Some("not-a-real-version"))
            .expect_err("unknown version should be rejected");

        assert_eq!(
            error.to_string(),
            "Unsupported JPC_JELLYFIN_VERSION: not-a-real-version"
        );
    }

    #[test]
    fn selected_versions_defaults_to_manual_targets() {
        let versions = selected_versions(None).expect("manual targets should be selected");

        assert_eq!(
            versions,
            vec!["10.7.7", "10.11.11", "12.0.0"]
        );
    }

    #[test]
    fn selected_versions_selects_one_explicit_version() {
        let versions =
            selected_versions(Some("10.7.7")).expect("known version should be selected");

        assert_eq!(versions, vec!["10.7.7"]);
    }
}
'''

caller_old = "let versions = crate::jellyfin_test_support::selected_versions()?;"
caller_new = '''let selected_version = std::env::var("JPC_JELLYFIN_VERSION").ok();
        let versions =
            crate::jellyfin_test_support::selected_versions(selected_version.as_deref())?;'''

support_text = support.read_text()
jellyfin_text = jellyfin.read_text()
playback_text = playback.read_text()

if support_text.count(old_function) != 1:
    sys.exit("ERROR: Selector implementation did not match exactly once.")

if support_text.count("mod tests {") != 0:
    sys.exit("ERROR: A tests module already exists in jellyfin_test_support.rs.")

if jellyfin_text.count(caller_old) != 1:
    sys.exit("ERROR: Expected exactly one selector call in jellyfin.rs.")

if playback_text.count(caller_old) != 2:
    sys.exit("ERROR: Expected exactly two selector calls in playback_gate.rs.")

timestamp = datetime.now().strftime("%Y%m%d-%H%M%S")

for path in (support, jellyfin, playback):
    backup = path.with_name(f"{path.name}.bak.{timestamp}")
    shutil.copy2(path, backup)
    print(f"Backup: {backup.relative_to(root)}")

support_text = support_text.replace(old_function, new_function, 1)
jellyfin_text = jellyfin_text.replace(caller_old, caller_new, 1)
playback_text = playback_text.replace(caller_old, caller_new)

support.write_text(support_text)
jellyfin.write_text(jellyfin_text)
playback.write_text(playback_text)

print("Updated selector, callers, and three unit tests.")

