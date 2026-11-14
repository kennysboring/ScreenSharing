//! Kernel lock: H.264 encode hangs the RX 580's VCE on kernels 7.2.2 and later (seen on 7.2.11,
//! reported as fixed in 7.3-rc2), while linux-lts 6.18 works. Encoding is only allowed on 6.18.

/// Only kernel line where H.264 encode was confirmed not to hang the VCE on this machine.
pub const SAFE_KERNEL_PREFIX: &str = "6.18.";

/// Whether encoding is allowed on a kernel with this release string (`uname -r`).
pub fn encode_allowed(release: &str) -> bool {
    release.trim().starts_with(SAFE_KERNEL_PREFIX)
}

/// What the encode kernel check let through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelCheck {
    /// 6.18 LTS
    Safe,
    /// Another kernel, let through by an explicit override (the caller warns)
    Overridden,
}

/// The kernel check of a program that encodes on the VCE (the probe's, without its
/// environment variable): 6.18 LTS passes; another kernel only with `allow_unsafe`, and the
/// refusal names the option.
pub fn check_encode_kernel(release: &str, allow_unsafe: bool) -> Result<KernelCheck, String> {
    if encode_allowed(release) {
        Ok(KernelCheck::Safe)
    } else if allow_unsafe {
        Ok(KernelCheck::Overridden)
    } else {
        Err(format!(
            "kernel {}: encoding on the VCE hangs it on 7.2.2 and later; only \
             {SAFE_KERNEL_PREFIX}x (LTS) is allowed. Nothing was opened. \
             --allow-unsafe-kernel overrides this, at the risk of a GPU hang",
            release.trim()
        ))
    }
}

/// Environment variable a GPU run must carry, set to `1`: only the scripts written for it set
/// it (~/screensharing-netem/probe-rate-steps.sh and the scenario scripts), after their own
/// kernel check. A program run by hand without it refuses before the portal or the GPU.
pub const GPU_RUN_ENV: &str = "SCREENSHARING_GPU_RUN";

/// Whether a run may open the portal and use the GPU: the kernel first (6.18 LTS), then
/// [`GPU_RUN_ENV`] set to `1` (`value` is its value, if any). The error says what is missing.
pub fn gpu_run_allowed(release: &str, value: Option<&std::ffi::OsStr>) -> Result<(), String> {
    if !encode_allowed(release) {
        return Err(format!(
            "kernel {}: GPU work only runs on {SAFE_KERNEL_PREFIX}x (LTS)",
            release.trim()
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

    #[test]
    fn test_check_encode_kernel_refuses_unless_overridden() {
        assert_eq!(
            check_encode_kernel("6.18.60-1-lts", false),
            Ok(KernelCheck::Safe)
        );
        assert_eq!(
            check_encode_kernel("6.18.60-1-lts", true),
            Ok(KernelCheck::Safe)
        );
        let e = check_encode_kernel("7.2.11-arch1-1", false).unwrap_err();
        assert!(e.starts_with("kernel 7.2.11-arch1-1:"), "{e}");
        assert!(e.contains("--allow-unsafe-kernel"), "{e}");
        assert_eq!(
            check_encode_kernel("7.2.11-arch1-1", true),
            Ok(KernelCheck::Overridden)
        );
    }

    #[test]
    fn test_gpu_run_needs_the_kernel_then_the_variable() {
        use std::ffi::OsStr;
        let one = Some(OsStr::new("1"));
        assert!(gpu_run_allowed("6.18.60-1-lts", one).is_ok());
        // The kernel is checked first, whatever the variable says
        let e = gpu_run_allowed("7.2.11-arch1-1", one).unwrap_err();
        assert!(e.starts_with("kernel 7.2.11-arch1-1:"), "{e}");
        for value in [
            None,
            Some(OsStr::new("")),
            Some(OsStr::new("0")),
            Some(OsStr::new("yes")),
        ] {
            let e = gpu_run_allowed("6.18.60-1-lts", value).unwrap_err();
            assert!(e.starts_with("SCREENSHARING_GPU_RUN=1 is not set"), "{e}");
        }
    }

    #[test]
    fn test_encode_allowed_only_on_6_18() {
        assert!(encode_allowed("6.18.60-1-lts"));
        assert!(encode_allowed("6.18.60-1-lts\n"));
        assert!(!encode_allowed("7.2.11-arch1-1"));
        assert!(!encode_allowed("6.1.100-1-lts"));
        // "6.180" must not pass as 6.18
        assert!(!encode_allowed("6.180.1"));
        assert!(!encode_allowed(""));
    }
}
