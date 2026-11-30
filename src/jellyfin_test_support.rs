use serde::Deserialize;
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

pub fn selected_versions(
    selected_version: Option<&str>,
) -> Result<Vec<String>, Box<dyn Error + Send + Sync>> {
    let manifest: Manifest = serde_json::from_str(include_str!("../tests/jellyfin/versions.json"))?;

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
    use super::{Manifest, selected_versions};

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
        let manifest: Manifest =
            serde_json::from_str(include_str!("../tests/jellyfin/versions.json"))
                .expect("Jellyfin version manifest should be valid");

        let expected: Vec<String> = manifest
            .targets
            .into_iter()
            .filter(|target| target.manual)
            .map(|target| target.id)
            .collect();

        let versions = selected_versions(None).expect("manual targets should be selected");

        assert_eq!(versions, expected);
    }

    #[test]
    fn selected_versions_selects_one_explicit_version() {
        let versions = selected_versions(Some("10.7.7")).expect("known version should be selected");

        assert_eq!(versions, vec!["10.7.7"]);
    }
}
