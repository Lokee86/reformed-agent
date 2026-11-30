//! Shared runtime version labeling.

/// Workspace package version embedded at compile time.
pub const PACKAGE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Optional git SHA captured by the build script or release environment.
pub const BUILD_GIT_SHA: Option<&str> = option_env!("HERMES_BUILD_GIT_SHA");

/// Return the optional build git SHA after trimming empty values.
pub fn build_git_sha() -> Option<&'static str> {
    BUILD_GIT_SHA.map(str::trim).filter(|sha| !sha.is_empty())
}

/// Human-readable version line for chat and CLI slash surfaces.
pub fn version_label() -> String {
    format_version_label(build_git_sha())
}

fn format_version_label(sha: Option<&str>) -> String {
    match sha {
        Some(sha) => format!("Reformed Agent v{PACKAGE_VERSION} ({sha})"),
        None => format!("Reformed Agent v{PACKAGE_VERSION}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_label_contains_product_and_version() {
        let label = version_label();
        assert!(label.starts_with("Reformed Agent v"));
        assert!(label.contains(PACKAGE_VERSION));
    }

    #[test]
    fn build_git_sha_is_empty_or_trimmed() {
        assert!(build_git_sha().is_none_or(|sha| !sha.is_empty() && sha == sha.trim()));
    }

    #[test]
    fn version_label_formats_both_build_metadata_cases() {
        let version = format!("Reformed Agent v{PACKAGE_VERSION}");
        assert_eq!(format_version_label(None), version);
        assert_eq!(
            format_version_label(Some("abc123def456")),
            format!("{version} (abc123def456)")
        );
    }
}
