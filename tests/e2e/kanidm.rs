use toml::Value;

// Get Kanidm version from Cargo.lock
// This is used to test our code against current Kanidm version used in the project
// Also, if kaniop deployed in dev mode and version mismatch, it will fail automatically
pub fn get_dependency_version() -> Option<String> {
    let cargo_lock_content = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../Cargo.lock"));
    let cargo_lock: Value = cargo_lock_content.parse::<Value>().unwrap();
    if let Some(packages) = cargo_lock.get("package").and_then(|p| p.as_array()) {
        for package in packages {
            if let Some(name) = package.get("name").and_then(|n| n.as_str()) {
                if name == "kanidm_client" {
                    return package
                        .get("version")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                }
            }
        }
    }
    None
}

/// Server image override, e.g. a drop-in Kanidm fork such as `ghcr.io/pando85/kubidmd`.
pub const KANIDM_IMAGE_ENV: &str = "E2E_KANIDM_IMAGE";
/// Expected default mail sender image when the server image is overridden.
pub const KANIDM_TOOLS_IMAGE_ENV: &str = "E2E_KANIDM_TOOLS_IMAGE";
/// RADIUS image when the server image is overridden.
pub const RADIUS_IMAGE_ENV: &str = "E2E_RADIUS_IMAGE";

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Upstream Kanidm server image of the locked `kanidm_client` version.
pub fn upstream_kanidm_image() -> String {
    format!("kanidm/server:{}", get_dependency_version().unwrap())
}

/// Server image override from `E2E_KANIDM_IMAGE`, if any.
pub fn kanidm_image_override() -> Option<String> {
    non_empty_env(KANIDM_IMAGE_ENV)
}

/// Server image the e2e suite deploys: `E2E_KANIDM_IMAGE` or the upstream locked version.
pub fn kanidm_image() -> String {
    kanidm_image_override().unwrap_or_else(upstream_kanidm_image)
}

/// Mail sender image the operator is expected to derive from [`kanidm_image`].
pub fn default_tools_image() -> String {
    match kanidm_image_override() {
        Some(_) => non_empty_env(KANIDM_TOOLS_IMAGE_ENV).unwrap_or_else(|| {
            panic!("{KANIDM_TOOLS_IMAGE_ENV} is required when {KANIDM_IMAGE_ENV} is set")
        }),
        None => format!("kanidm/tools:{}", get_dependency_version().unwrap()),
    }
}

/// RADIUS image to deploy, explicit when the server image is overridden.
pub fn radius_image_override() -> Option<String> {
    kanidm_image_override().map(|_| {
        non_empty_env(RADIUS_IMAGE_ENV).unwrap_or_else(|| {
            panic!("{RADIUS_IMAGE_ENV} is required when {KANIDM_IMAGE_ENV} is set")
        })
    })
}
