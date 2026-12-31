//! Kernel lock: H.264 encode hangs the RX 580's VCE on kernels 7.2.2 and later (seen on
//! 7.2.11), so there encoding only runs on the kernels where it was tested, listed in
//! `accepted-kernels.txt` (at the crate's root; the GPU scripts read the same file). Which cards
//! this is about is in [`crate::gpu`].

/// The accepted kernels file, embedded at build time: the only list.
const ACCEPTED_KERNELS_FILE: &str = include_str!("../accepted-kernels.txt");

/// The entries of the accepted kernels file: an exact release, or a prefix ending in `*`.
pub fn accepted_kernels() -> impl Iterator<Item = &'static str> {
    ACCEPTED_KERNELS_FILE
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
}

/// The accepted kernels, for messages: `6.18.*, 7.3.7-arch1-1`.
pub fn accepted_list() -> String {
    accepted_kernels().collect::<Vec<_>>().join(", ")
}

/// Whether an entry of the list matches a release (the same as the scripts' `[[ $r == $p ]]`
/// for the entries the list allows).
fn entry_matches(entry: &str, release: &str) -> bool {
    match entry.strip_suffix('*') {
        Some(prefix) => release.starts_with(prefix),
        None => release == entry,
    }
}

/// Whether encoding is allowed on a kernel with this release string (`uname -r`): only on
/// one of the accepted kernels.
pub fn encode_allowed(release: &str) -> bool {
    let release = release.trim();
    !release.is_empty() && accepted_kernels().any(|entry| entry_matches(entry, release))
}

/// What the encode kernel check let through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelCheck {
    /// An accepted kernel
    Safe,
    /// Another kernel, let through by an explicit override (the caller warns)
    Overridden,
}

/// The kernel check of a program that encodes on the VCE (the probe's, without its
/// environment variable): an accepted kernel passes; another only with `allow_unsafe`, and the
/// refusal lists the accepted kernels and names the option.
pub fn check_encode_kernel(release: &str, allow_unsafe: bool) -> Result<KernelCheck, String> {
    if encode_allowed(release) {
        Ok(KernelCheck::Safe)
    } else if allow_unsafe {
        Ok(KernelCheck::Overridden)
    } else {
        Err(format!(
            "kernel {}: encoding on the VCE only runs on the kernels where it was tested \
             (accepted: {}). Nothing was opened. --allow-unsafe-kernel overrides this, at the \
             risk of a GPU hang",
            release.trim(),
            accepted_list()
        ))
    }
}

/// Environment variable a GPU run must carry, set to `1`: only the scripts written for it set
/// it (~/screensharing-netem/probe-rate-steps.sh and the scenario scripts), after their own
/// kernel check. A program run by hand without it refuses before the portal or the GPU.
pub const GPU_RUN_ENV: &str = "SCREENSHARING_GPU_RUN";

/// Whether a run may open the portal and use the GPU: the kernel first (an accepted one), then
/// [`GPU_RUN_ENV`] set to `1` (`value` is its value, if any). The error says what is missing.
pub fn gpu_run_allowed(release: &str, value: Option<&std::ffi::OsStr>) -> Result<(), String> {
    if !encode_allowed(release) {
        return Err(format!(
            "kernel {}: GPU work only runs on the kernels where encode was tested \
             (accepted: {})",
            release.trim(),
            accepted_list()
        ));
    }
    if value.and_then(|v| v.to_str()) != Some("1") {
        return Err(format!(
            "{GPU_RUN_ENV}=1 is not set: GPU runs go through the scripts that set it \
             (~/screensharing-netem/probe-rate-steps.sh, the scenario scripts); nothing was \
             opened. Use --check-args to check the arguments alone"
        ));
    }
    Ok(())
}

/// Release string of the running kernel.
pub fn running_release() -> std::io::Result<String> {
    Ok(std::fs::read_to_string("/proc/sys/kernel/osrelease")?
        .trim()
        .to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACCEPTED: [&str; 3] = ["6.18.60-1-lts", "6.18.61-1-lts\n", "7.3.7-arch1-1"];
    const REFUSED: [&str; 10] = [
        "7.2.11-arch1-1",
        "7.3.8-arch1-1",
        "7.3.7-arch1-2",
        "7.3.7",
        "7.3.7-arch1-1-custom",
        "7.4.1-arch1-1",
        "6.1.100-1-lts",
        // "6.180" must not pass as 6.18
        "6.180.1",
        "6.18",
        "",
    ];

    #[test]
    fn test_encode_allowed_only_on_the_accepted_kernels() {
        for release in ACCEPTED {
            assert!(encode_allowed(release), "{release:?}");
        }
        for release in REFUSED {
            assert!(!encode_allowed(release), "{release:?}");
        }
    }

    #[test]
    fn test_the_list_is_6_18_and_7_3_7() {
        assert_eq!(accepted_list(), "6.18.*, 7.3.7-arch1-1");
    }

    #[test]
    fn test_list_entries_mean_the_same_in_rust_and_bash() {
        // The scripts match with `[[ $(uname -r) == $entry ]]`: only a trailing `*` keeps the
        // two readings equal (`?`, `[` or a `*` elsewhere would be a glob in bash only)
        for entry in accepted_kernels() {
            let body = entry.strip_suffix('*').unwrap_or(entry);
            assert!(!body.is_empty(), "{entry:?}");
            assert!(
                !body.contains(['*', '?', '[', ']', '\\']) && !body.contains(char::is_whitespace),
                "{entry:?}"
            );
        }
    }

    #[test]
    fn test_check_encode_kernel_refuses_unless_overridden() {
        for release in ACCEPTED {
            assert_eq!(check_encode_kernel(release, false), Ok(KernelCheck::Safe));
            assert_eq!(check_encode_kernel(release, true), Ok(KernelCheck::Safe));
        }
        let e = check_encode_kernel("7.3.8-arch1-1", false).unwrap_err();
        assert!(e.starts_with("kernel 7.3.8-arch1-1:"), "{e}");
        assert!(e.contains("(accepted: 6.18.*, 7.3.7-arch1-1)"), "{e}");
        assert!(e.contains("--allow-unsafe-kernel"), "{e}");
        assert_eq!(
            check_encode_kernel("7.3.8-arch1-1", true),
            Ok(KernelCheck::Overridden)
        );
    }

    #[test]
    fn test_gpu_run_needs_the_kernel_then_the_variable() {
        use std::ffi::OsStr;
        let one = Some(OsStr::new("1"));
        for release in ACCEPTED {
            assert!(gpu_run_allowed(release, one).is_ok(), "{release:?}");
        }
        // The kernel is checked first, whatever the variable says
        let e = gpu_run_allowed("7.2.11-arch1-1", one).unwrap_err();
        assert!(e.starts_with("kernel 7.2.11-arch1-1:"), "{e}");
        assert!(e.contains("(accepted: 6.18.*, 7.3.7-arch1-1)"), "{e}");
        for value in [
            None,
            Some(OsStr::new("")),
            Some(OsStr::new("0")),
            Some(OsStr::new("yes")),
        ] {
            let e = gpu_run_allowed("7.3.7-arch1-1", value).unwrap_err();
            assert!(e.starts_with("SCREENSHARING_GPU_RUN=1 is not set"), "{e}");
        }
    }
}
