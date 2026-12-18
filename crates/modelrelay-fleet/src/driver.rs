//! What a model's server has said of the NVIDIA drivers it was started on.
//!
//! A server built with a newer CUDA than a machine's driver supports stops
//! the moment it reaches for the GPU. By then the image is pulled and the
//! model downloaded: ten minutes of a rental, and of a caller's wait. The
//! next machine with a driver as old ends the same way, and where such a
//! host is the cheapest listed, it is the first tried again.
//!
//! The server names the driver it found, and a cloud that lists each host's
//! driver can be asked for a newer one. Nothing here is stored on its own:
//! it is read off the reasons the model's instances failed for, which the
//! fleet keeps as history, so it is the same after a restart as before one.

use crate::state::InstanceRecord;

/// How `torch`, which vLLM runs on, says a machine's driver is older than
/// the CUDA it was built with, up to the number: the newest CUDA the driver
/// supports, as CUDA numbers its versions.
const TOO_OLD: &str = "driver on your system is too old (found version ";

/// Native CUDA / GGML error lines indicating the host NVIDIA driver is too old
/// or incompatible with the CUDA runtime / fatbin compression used by the binary.
const NATIVE_DRIVER_ERRORS: [&str; 7] = [
    "CUDA driver version is insufficient for CUDA runtime version",
    "cudaErrorInsufficientDriver",
    "cudaErrorCallRequiresNewerDriver",
    "call requires newer driver",
    "forward compatibility was attempted on non supported HW",
    "the provided PTX was compiled with an unsupported toolchain",
    "cudaErrorUnsupportedPtxVersion",
];

/// Returns the last log line showing a native CUDA / GGML driver-too-old error,
/// if any.
#[must_use]
pub fn native_driver_error_line(text: &str) -> Option<&str> {
    text.lines().rev().find_map(|line| {
        let trimmed = line.trim();
        NATIVE_DRIVER_ERRORS
            .iter()
            .any(|needle| trimmed.contains(needle))
            .then_some(trimmed)
    })
}

/// The newest CUDA a machine's driver supports, where `text` holds a server
/// saying that is too old. It is CUDA's own number for a version: 1000 times
/// the major version plus 10 times the minor, so `12060` is CUDA 12.6.
#[must_use]
pub fn found_too_old(text: &str) -> Option<u32> {
    let rest = &text[text.rfind(TOO_OLD)? + TOO_OLD.len()..];
    let digits = rest
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>();
    digits.parse().ok()
}

/// CUDA's number for a version as it is written: `12060` as `12.6`.
#[must_use]
pub fn cuda(version: u32) -> String {
    format!("{}.{}", version / 1000, version % 1000 / 10)
}

/// The CUDA major version a driver must reach for a server that found
/// `version` too old. A driver runs what was built with any CUDA of its own
/// major version (NVIDIA's minor version compatibility), so a driver that is
/// too old is a major version behind: nothing short of the next will do.
#[must_use]
pub const fn needed_major(version: u32) -> u32 {
    version / 1000 + 1
}

/// Why an instance failed whose server found the machine's driver too old.
/// It quotes the server, which is what [`floor`] reads later.
#[must_use]
pub fn too_old_reason(version: u32) -> String {
    format!(
        "the machine's NVIDIA driver is too old for the model's server, whose log says: The \
         NVIDIA driver on your system is too old (found version {version}). That driver is for \
         CUDA {}; a machine listed with one short of CUDA {} is no longer rented for this model",
        cuda(version),
        needed_major(version)
    )
}

/// The CUDA major version the driver of a model's next machine must reach,
/// going by how `instances`, the model's own, have failed. `None` when no
/// server of the model's has found a driver too old.
#[must_use]
pub fn floor<'a>(instances: impl IntoIterator<Item = &'a InstanceRecord>) -> Option<u32> {
    instances
        .into_iter()
        .filter(|instance| instance.failed)
        .filter_map(|instance| found_too_old(instance.end_reason.as_deref()?))
        .map(needed_major)
        .max()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a rented RTX A6000's vLLM printed, as the fleet quoted it.
    const QUOTED: &str = "the model server exited before it was ready; its log says: \
        RuntimeError: The NVIDIA driver on your system is too old (found version 12060). Please \
        update your GPU driver by downloading and installing a new version from the URL: \
        http://www.nvidia.com/Download/index.aspx Alternatively, go to: https://pytorch.org to \
        install a PyTorch version that has been comp…";

    fn ended(reason: Option<&str>, failed: bool) -> InstanceRecord {
        let mut record: InstanceRecord = serde_json::from_value(serde_json::json!({
            "id": "i",
            "owner": "acct",
            "model_id": "m",
            "runtime": "vllm",
            "fingerprint": "f",
            "name": "mr-fleet-i",
            "token_hash": "h",
            "state": "terminated",
            "created_at": 1,
        }))
        .expect("record");
        record.end_reason = reason.map(str::to_string);
        record.failed = failed;
        record
    }

    #[test]
    fn the_driver_a_server_found_too_old_is_read_from_what_it_said() {
        assert_eq!(found_too_old(QUOTED), Some(12060));
        assert_eq!(found_too_old(&too_old_reason(12060)), Some(12060));
        assert_eq!(found_too_old("CUDA out of memory"), None);
        // Something else that is too old says nothing of the driver.
        assert_eq!(found_too_old("glibc is too old (found version 2)"), None);
        assert_eq!(
            found_too_old("driver on your system is too old (found version unknown)"),
            None
        );
    }

    #[test]
    fn a_driver_found_too_old_is_a_major_version_behind() {
        assert_eq!(cuda(12060), "12.6");
        assert_eq!(cuda(13000), "13.0");
        assert_eq!(cuda(11080), "11.8");
        assert_eq!(needed_major(12060), 13);
        assert_eq!(needed_major(12000), 13);
        assert_eq!(needed_major(11080), 12);
        let reason = too_old_reason(12060);
        assert!(reason.contains("for CUDA 12.6;"), "{reason}");
        assert!(reason.contains("short of CUDA 13 "), "{reason}");
    }

    #[test]
    fn a_models_floor_is_the_highest_its_failures_ask_for() {
        assert_eq!(floor(&[]), None);
        assert_eq!(floor(&[ended(Some("idle"), false)]), None);
        assert_eq!(floor(&[ended(None, true)]), None);
        assert_eq!(floor(&[ended(Some("CUDA out of memory"), true)]), None);
        assert_eq!(floor(&[ended(Some(QUOTED), true)]), Some(13));
        // A reason that was kept on an instance that did not fail, such as
        // one being let go anyway, is not a failure to learn from.
        assert_eq!(floor(&[ended(Some(QUOTED), false)]), None);
        assert_eq!(
            floor(&[
                ended(Some(&too_old_reason(11080)), true),
                ended(Some(QUOTED), true),
                ended(Some("idle"), false),
            ]),
            Some(13)
        );
    }
}
