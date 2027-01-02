use kaniop_k8s_util::resources::{get_image_repository, get_image_tag};

pub const KANIDM_CLIENT_VERSION: &str = env!("KANIDM_CLIENT_VERSION");

/// Official Kubidm server image repository.
///
/// Kubidm is a drop-in fork of Kanidm: swapping `kanidm/server` for this image keeps the data
/// volume, configuration, `kanidmd` command and client API unchanged. Its `MAJOR.MINOR` is the
/// upstream storage series it ships, one minor series ahead of the Kanidm release it replaces
/// in place (Kanidm 1.12.x upgrades to Kubidm 1.13.x).
pub const KUBIDM_SERVER_REPOSITORY: &str = "ghcr.io/pando85/kubidmd";
/// Official Kubidm counterpart of `kanidm/tools`.
pub const KUBIDM_TOOLS_REPOSITORY: &str = "ghcr.io/pando85/kubidm-tools";
/// Official Kubidm counterpart of `kanidm/radius`.
pub const KUBIDM_RADIUS_REPOSITORY: &str = "ghcr.io/pando85/radius";

/// Whether the image is an official Kubidm server image, with any tag or digest.
pub fn is_kubidm_image(image: &str) -> bool {
    get_image_repository(image) == KUBIDM_SERVER_REPOSITORY
}

/// Whether a Kanidm server image tag is supported by the Kanidm client SDK in use.
///
/// Unparseable tags (moving tags such as `latest`) are accepted.
pub fn is_version_compatible(image_tag: &str) -> bool {
    let client_parts = parse_semver(KANIDM_CLIENT_VERSION);
    let image_parts = parse_semver(image_tag);

    match (client_parts, image_parts) {
        (Some((c_major, c_minor, _)), Some((i_major, i_minor, _))) => {
            i_major == c_major && i_minor <= c_minor
        }
        _ => true,
    }
}

/// Whether a Kubidm server image tag is supported by the Kanidm client SDK in use.
///
/// A Kubidm series is the drop-in successor of the previous Kanidm series, so it is
/// compatible with a client one minor version behind it. Unparseable tags (moving tags such
/// as `devel` or `latest`) are accepted, like for Kanidm.
pub fn is_kubidm_version_compatible(image_tag: &str) -> bool {
    let client_parts = parse_semver(KANIDM_CLIENT_VERSION);
    let image_parts = parse_semver(image_tag);

    match (client_parts, image_parts) {
        (Some((c_major, c_minor, _)), Some((i_major, i_minor, _))) => {
            i_major == c_major && i_minor <= c_minor + 1
        }
        _ => true,
    }
}

/// Whether a server image reference is supported by the Kanidm client SDK in use, applying
/// the Kubidm policy to Kubidm images and the Kanidm policy to every other image.
///
/// Images without a tag (digest-only references) are accepted.
pub fn is_image_compatible(image: &str) -> bool {
    match get_image_tag(image) {
        None => true,
        Some(tag) if is_kubidm_image(image) => is_kubidm_version_compatible(&tag),
        Some(tag) => is_version_compatible(&tag),
    }
}

fn parse_semver(version: &str) -> Option<(u64, u64, u64)> {
    let version = version.trim_start_matches('v');
    let parts: Vec<&str> = version.split('.').collect();

    if parts.len() >= 3 {
        let major = parts[0].parse().ok()?;
        let minor = parts[1].parse().ok()?;
        let patch = parts[2].split('-').next()?.parse().ok()?;
        Some((major, minor, patch))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client_major_minor() -> (u64, u64) {
        let (major, minor, _) = parse_semver(KANIDM_CLIENT_VERSION).unwrap();
        (major, minor)
    }

    #[test]
    fn test_parse_semver() {
        assert_eq!(parse_semver("1.8.6"), Some((1, 8, 6)));
        assert_eq!(parse_semver("v1.8.6"), Some((1, 8, 6)));
        assert_eq!(parse_semver("1.8.6-dev"), Some((1, 8, 6)));
        assert_eq!(parse_semver("invalid"), None);
    }

    #[test]
    fn test_is_version_compatible() {
        assert!(is_version_compatible("1.8.6"));
        assert!(is_version_compatible("1.8.0"));
        assert!(is_version_compatible("1.7.9"));
        assert!(!is_version_compatible("11.9.0"));
    }

    #[test]
    fn kanidm_rejects_next_minor_but_kubidm_accepts_it() {
        let (major, minor) = client_major_minor();
        let current = format!("{major}.{minor}.0");
        let next = format!("{major}.{}.0", minor + 1);
        let after_next = format!("{major}.{}.0", minor + 2);
        let next_major = format!("{}.0.0", major + 1);

        assert!(is_version_compatible(&current));
        assert!(!is_version_compatible(&next));

        assert!(is_kubidm_version_compatible(&current));
        assert!(is_kubidm_version_compatible(&next));
        assert!(is_kubidm_version_compatible(&format!("{next}-dev")));
        assert!(!is_kubidm_version_compatible(&after_next));
        assert!(!is_kubidm_version_compatible(&next_major));
        assert!(is_kubidm_version_compatible("devel"));
    }

    #[test]
    fn recognizes_only_official_kubidm_server_repository() {
        for image in [
            "ghcr.io/pando85/kubidmd",
            "ghcr.io/pando85/kubidmd:1.13.0",
            "ghcr.io/pando85/kubidmd:devel@sha256:deadbeef",
            "ghcr.io/pando85/kubidmd@sha256:deadbeef",
        ] {
            assert!(is_kubidm_image(image), "{image}");
        }
        for image in [
            "kanidm/server:1.12.4",
            "docker.io/kanidm/server:1.12.4",
            "ghcr.io/pando85/kubidm-tools:1.13.0",
            "ghcr.io/pando85/radius:1.13.0",
            "example.com/pando85/kubidmd:1.13.0",
            "ghcr.io/pando85/kubidmd-fork:1.13.0",
        ] {
            assert!(!is_kubidm_image(image), "{image}");
        }
    }

    #[test]
    fn image_compatibility_applies_the_policy_of_the_image_distribution() {
        let (major, minor) = client_major_minor();
        let next = format!("{major}.{}.0", minor + 1);
        let after_next = format!("{major}.{}.0", minor + 2);

        // Kanidm behaviour is unchanged, whatever the registry.
        assert!(is_image_compatible(&format!(
            "kanidm/server:{KANIDM_CLIENT_VERSION}"
        )));
        assert!(!is_image_compatible(&format!("kanidm/server:{next}")));
        assert!(!is_image_compatible(&format!(
            "registry.example.com:5000/kanidm/server:{next}@sha256:deadbeef"
        )));
        assert!(is_image_compatible("kanidm/server:latest"));
        assert!(is_image_compatible("kanidm/server@sha256:deadbeef"));
        assert!(!is_image_compatible("kanidm/server:99.0.0"));

        assert!(is_image_compatible(&format!(
            "{KUBIDM_SERVER_REPOSITORY}:{next}"
        )));
        assert!(is_image_compatible(&format!(
            "{KUBIDM_SERVER_REPOSITORY}:{next}@sha256:deadbeef"
        )));
        assert!(!is_image_compatible(&format!(
            "{KUBIDM_SERVER_REPOSITORY}:{after_next}"
        )));
        assert!(is_image_compatible(&format!(
            "{KUBIDM_SERVER_REPOSITORY}:devel@sha256:deadbeef"
        )));
    }
}
