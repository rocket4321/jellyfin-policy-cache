
from datetime import datetime
from pathlib import Path
import shutil
import sys

ROOT = Path(__file__).resolve().parents[1]

MAIN = ROOT / "src/main.rs"
JELLYFIN = ROOT / "src/jellyfin.rs"
PLAYBACK = ROOT / "src/playback_gate.rs"
HELPER = ROOT / "src/jellyfin_test_support.rs"

HELPER_SOURCE = '''use serde::Deserialize;
use std::error::Error;

#[derive(Deserialize)]
struct Manifest {
    targets: Vec<Target>,
}

#[derive(Deserialize)]
struct Target {
    id: String,
    manual: bool,
}

pub fn selected_versions() -> Result<Vec<String>, Box<dyn Error + Send + Sync>> {
    let manifest: Manifest =
        serde_json::from_str(include_str!("../tests/jellyfin/versions.json"))?;

    match std::env::var("JPC_JELLYFIN_VERSION") {
        Ok(selected) => {
            if manifest.targets.iter().any(|target| target.id == selected) {
                Ok(vec![selected])
            } else {
                Err(format!("Unsupported JPC_JELLYFIN_VERSION: {selected}").into())
            }
        }
        Err(std::env::VarError::NotPresent) => Ok(
            manifest
                .targets
                .into_iter()
                .filter(|target| target.manual)
                .map(|target| target.id)
                .collect(),
        ),
        Err(error) => Err(error.into()),
    }
}
'''

MAIN_OLD = "mod jellyfin;"

MAIN_NEW = '''mod jellyfin;
#[cfg(test)]
mod jellyfin_test_support;'''

JELLYFIN_OLD = '''        let selected_version = match std::env::var("JPC_JELLYFIN_VERSION") {
            Ok(version) if ["10.7.7", "10.11.11", "12.0.0"].contains(&version.as_str()) => {
                Some(version)
            }
            Ok(version) => {
                return Err(format!("Unsupported JPC_JELLYFIN_VERSION: {version}").into());
            }
            Err(std::env::VarError::NotPresent) => None,
            Err(error) => return Err(error.into()),
        };

        for version in ["10.7.7", "10.11.11", "12.0.0"]
            .into_iter()
            .filter(|version| {
                selected_version
                    .as_deref()
                    .is_none_or(|selected| selected == *version)
            })
        {'''

JELLYFIN_NEW = '''        let versions = crate::jellyfin_test_support::selected_versions()?;

        for version in versions {'''

MOUNTED_OLD = '''        let selected_version = std::env::var("JPC_JELLYFIN_VERSION").ok();
        let versions = ["10.7.7", "10.11.11", "12.0.0"];

        if selected_version
            .as_deref()
            .is_some_and(|version| !versions.contains(&version))
        {
            return Err(format!(
                "Unsupported JPC_JELLYFIN_VERSION: {}",
                selected_version.unwrap()
            )
            .into());
        }

        for version in versions.into_iter().filter(|version| {
            selected_version
                .as_deref()
                .is_none_or(|selected| selected == *version)
        }) {'''

MOUNTED_NEW = '''        let versions = crate::jellyfin_test_support::selected_versions()?;

        for version in versions {'''

PLAYBACK_OLD = '''        let selected = std::env::var("JPC_JELLYFIN_VERSION").ok();
        let versions = ["10.7.7", "10.11.11", "12.0.0"];
        if selected
            .as_deref()
            .is_some_and(|version| !versions.contains(&version))
        {
            return Err(format!("Unsupported JPC_JELLYFIN_VERSION: {}", selected.unwrap()).into());
        }

        for version in versions.into_iter().filter(|version| {
            selected
                .as_deref()
                .is_none_or(|selected| selected == *version)
        }) {'''

PLAYBACK_NEW = '''        let versions = crate::jellyfin_test_support::selected_versions()?;

        for version in versions {'''


def require_once(source, old, description):
    count = source.count(old)
    if count != 1:
        raise RuntimeError(
            f"{description}: expected exactly one match, found {count}"
        )


def main():
    if HELPER.exists():
        raise RuntimeError(f"Refusing to overwrite existing file: {HELPER}")

    if not (ROOT / "tests/jellyfin/versions.json").is_file():
        raise RuntimeError("tests/jellyfin/versions.json is missing")

    sources = {
        MAIN: MAIN.read_text(),
        JELLYFIN: JELLYFIN.read_text(),
        PLAYBACK: PLAYBACK.read_text(),
    }

    require_once(sources[MAIN], MAIN_OLD, "main.rs module declaration")
    require_once(sources[JELLYFIN], JELLYFIN_OLD, "jellyfin.rs target loop")
    require_once(sources[PLAYBACK], MOUNTED_OLD, "mounted FUSE target loop")
    require_once(sources[PLAYBACK], PLAYBACK_OLD, "playback gate target loop")

    if "jellyfin_test_support" in sources[MAIN]:
        raise RuntimeError("main.rs already references jellyfin_test_support")

    timestamp = datetime.now().strftime("%Y%m%d-%H%M%S")
    changed = [MAIN, JELLYFIN, PLAYBACK]

    for path in changed:
        backup = path.with_name(f"{path.name}.bak.{timestamp}")
        shutil.copy2(path, backup)
        print(f"Backup: {backup.relative_to(ROOT)}")

    sources[MAIN] = sources[MAIN].replace(MAIN_OLD, MAIN_NEW, 1)
    sources[JELLYFIN] = sources[JELLYFIN].replace(
        JELLYFIN_OLD, JELLYFIN_NEW, 1
    )
    sources[PLAYBACK] = sources[PLAYBACK].replace(
        MOUNTED_OLD, MOUNTED_NEW, 1
    )
    sources[PLAYBACK] = sources[PLAYBACK].replace(
        PLAYBACK_OLD, PLAYBACK_NEW, 1
    )

    for path, source in sources.items():
        path.write_text(source)

    HELPER.write_text(HELPER_SOURCE)

    print(f"Created: {HELPER.relative_to(ROOT)}")
    print("Patched all three Rust source files.")


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        print(f"PATCH ABORTED: {error}", file=sys.stderr)
        sys.exit(1)

