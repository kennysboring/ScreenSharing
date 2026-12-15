//! Kernel lock: H.264 encode hangs the RX 580's VCE on the 7.2 line (from 7.2.2, seen on
//! 7.2.11), while linux-lts 6.18 and 7.3.7 work (the fix is reported in 7.3-rc2). Encoding is
//! refused on 7.2.x and on a release string that cannot be read.

/// The kernel line (`major.minor`) where H.264 encode hangs the VCE on this machine.
pub const BAD_KERNEL_LINE: &str = "7.2";

/// Whether encoding is allowed on a kernel with this release string (`uname -r`): any kernel
/// but the 7.2 line, provided `major.minor` can be read.
pub fn encode_allowed(release: &str) -> bool {
    let mut parts = release.trim().split(['.', '-']);
    let (Some(major), Some(minor)) = (parts.next(), parts.next()) else {
        return false;
    };
    let (Ok(major), Ok(minor)) = (major.parse::<u32>(), minor.parse::<u32>()) else {
        return false;
    };
    format!("{major}.{minor}") != BAD_KERNEL_LINE
}

/// What the encode kernel check let through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelCheck {
    /// Not the 7.2 line
    Safe,
    /// Another kernel, let through by an explicit override (the caller warns)
    Overridden,
}

/// The kernel check of a program that encodes on the VCE (the probe's, without its
/// environment variable): any kernel but 7.2.x passes; 7.2.x only with `allow_unsafe`, and the
/// refusal names the option.
pub fn check_encode_kernel(release: &str, allow_unsafe: bool) -> Result<KernelCheck, String> {
    if encode_allowed(release) {
        Ok(KernelCheck::Safe)
    } else if allow_unsafe {
        Ok(KernelCheck::Overridden)
    } else {
        Err(format!(
            "kernel {}: encoding on the VCE hangs it on {BAD_KERNEL_LINE}.x (use 6.18 LTS \
             or 7.3.7+). Nothing was opened. --allow-unsafe-kernel overrides this, at the \
             risk of a GPU hang",
            release.trim()
        ))
    }
}

/// Environment variable a GPU run must carry, set to `1`: only the scripts written for it set
/// it (~/screensharing-netem/probe-rate-steps.sh and the scenario scripts), after their own
/// kernel check. A program run by hand without it refuses before the portal or the GPU.
pub const GPU_RUN_ENV: &str = "SCREENSHARING_GPU_RUN";

/// Whether a run may open the portal and use the GPU: the kernel first (not 7.2.x), then
/// [`GPU_RUN_ENV`] set to `1` (`value` is its value, if any). The error says what is missing.
pub fn gpu_run_allowed(release: &str, value: Option<&std::ffi::OsStr>) -> Result<(), String> {
    if !encode_allowed(release) {
        return Err(format!(
            "kernel {}: GPU work does not run on {BAD_KERNEL_LINE}.x (use 6.18 LTS or 7.3.7+)",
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
        assert_eq!(
            check_encode_kernel("7.3.7-arch1-1", false),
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
        assert!(gpu_run_allowed("7.3.7-arch1-1", one).is_ok());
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
    fn test_encode_refused_only_on_7_2() {
        assert!(encode_allowed("6.18.60-1-lts"));
        assert!(encode_allowed("6.18.60-1-lts\n"));
        assert!(encode_allowed("7.3.7-arch1-1"));
        assert!(encode_allowed("7.3.0-rc2"));
        assert!(encode_allowed("6.1.100-1-lts"));
        assert!(encode_allowed("8.0.1"));
        assert!(!encode_allowed("7.2.11-arch1-1"));
        assert!(!encode_allowed("7.2.0"));
        assert!(!encode_allowed("7.2-rc1"));
        // Neither "7.20" nor "17.2" is the 7.2 line
        assert!(encode_allowed("7.20.1"));
        assert!(encode_allowed("17.2.1"));
        // A release that cannot be read is refused
        assert!(!encode_allowed(""));
        assert!(!encode_allowed("7"));
        assert!(!encode_allowed("seven.two"));
    }
}
