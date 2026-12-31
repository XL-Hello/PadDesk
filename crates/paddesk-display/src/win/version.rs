use windows::{
    core::{w, PCWSTR},
    Win32::Devices::{
        DeviceAndDriverInstallation::{
            CM_Get_DevNode_PropertyW, CM_Get_Device_ID_ListW, CM_Get_Device_ID_List_SizeW,
            CM_Locate_DevNodeW, CM_GETIDLIST_FILTER_ENUMERATOR, CM_GETIDLIST_FILTER_PRESENT,
            CM_LOCATE_DEVNODE_NORMAL, CR_BUFFER_SMALL, CR_SUCCESS,
        },
        Properties::{DEVPKEY_Device_DriverVersion, DEVPROPTYPE, DEVPROP_TYPE_STRING},
    },
};

/// Best-effort PnP probe independent of whether the virtual connector is active.
pub(super) fn installed() -> Option<String> {
    const FILTER: u32 = CM_GETIDLIST_FILTER_ENUMERATOR | CM_GETIDLIST_FILTER_PRESENT;
    for _ in 0..3 {
        let mut length = 0;
        // SAFETY: ROOT is a static wide string and the output length is writable.
        if unsafe { CM_Get_Device_ID_List_SizeW(&mut length, w!("ROOT"), FILTER) } != CR_SUCCESS {
            return None;
        }
        let mut instances = vec![0u16; length as usize];
        // SAFETY: The ID buffer is allocated to the length returned by CfgMgr32.
        match unsafe { CM_Get_Device_ID_ListW(w!("ROOT"), &mut instances, FILTER) } {
            CR_SUCCESS => {
                return instances
                    .split_inclusive(|unit| *unit == 0)
                    .find(|instance| {
                        String::from_utf16_lossy(instance)
                            .to_ascii_uppercase()
                            .starts_with(r"ROOT\MTTVDD\")
                    })
                    .and_then(driver_version);
            }
            CR_BUFFER_SMALL => continue,
            _ => return None,
        }
    }
    None
}

fn driver_version(instance: &[u16]) -> Option<String> {
    if instance.last() != Some(&0) {
        return None;
    }
    let mut node = 0;
    // SAFETY: The instance string is NUL-terminated and the device node output is writable.
    if unsafe {
        CM_Locate_DevNodeW(
            &mut node,
            PCWSTR(instance.as_ptr()),
            CM_LOCATE_DEVNODE_NORMAL,
        )
    } != CR_SUCCESS
    {
        return None;
    }
    let mut buffer = [0u16; 128];
    let mut bytes = size_of_val(&buffer) as u32;
    let mut property_type = DEVPROPTYPE(0);
    // SAFETY: The buffer is writable for the specified byte count and the property outputs are live.
    let status = unsafe {
        CM_Get_DevNode_PropertyW(
            node,
            &DEVPKEY_Device_DriverVersion,
            &mut property_type,
            Some(buffer.as_mut_ptr().cast::<u8>()),
            &mut bytes,
            0,
        )
    };
    if status != CR_SUCCESS || property_type != DEVPROP_TYPE_STRING {
        return None;
    }
    let end = buffer.iter().position(|unit| *unit == 0)?;
    String::from_utf16(&buffer[..end])
        .ok()
        .filter(|version| !version.is_empty())
}
