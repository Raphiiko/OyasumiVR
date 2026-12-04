use super::OVR_CONTEXT;
use raphii_openvr_rs as ovr;

const DOORMAN_DONGLE_PREFIX: &str = "OHDG-";

pub(super) fn is_doorman_dongle(dongle_id: &str) -> bool {
    dongle_id.starts_with(DOORMAN_DONGLE_PREFIX)
}

/// Sends openhouse's `"poweroff"` debug request to the tracked device and accepts only `"ok"`.
pub(super) async fn power_off_device(device_index: u32) -> Result<(), String> {
    let context_guard = OVR_CONTEXT.lock().await;
    if context_guard.is_none() {
        return Err(String::from("OPENVR_NOT_INITIALIZED"));
    }
    let debug: ovr::raw::VR_IVRDebug_FnTable =
        unsafe { super::interface_table(ovr::raw::IVRDebug_Version)? };
    let driver_debug_request = debug
        .DriverDebugRequest
        .ok_or("Missing DriverDebugRequest")?;
    let mut response = [0u8; 512];
    unsafe {
        driver_debug_request(
            device_index,
            c"poweroff".as_ptr().cast_mut(),
            response.as_mut_ptr().cast(),
            response.len() as u32,
        );
    }
    parse_power_off_response(&response)
}

fn parse_power_off_response(response: &[u8]) -> Result<(), String> {
    let length = response
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(response.len());
    let reply = String::from_utf8_lossy(&response[..length]);
    if reply == "ok" {
        Ok(())
    } else if reply.is_empty() {
        Err(String::from("EMPTY_RESPONSE"))
    } else {
        Err(reply.into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::parse_power_off_response;

    #[test]
    fn power_off_response_accepts_only_ok() {
        assert_eq!(parse_power_off_response(b"ok\0trailing"), Ok(()));
        assert_eq!(
            parse_power_off_response(b"not a device that can be powered off\0"),
            Err("not a device that can be powered off".into())
        );
        assert_eq!(
            parse_power_off_response(b"\0"),
            Err("EMPTY_RESPONSE".into())
        );
    }
}
