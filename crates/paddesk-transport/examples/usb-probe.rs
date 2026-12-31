#[cfg(not(target_os = "android"))]
#[tokio::main(flavor = "current_thread")]
async fn main() -> std::io::Result<()> {
    use paddesk_transport::adb::{
        connect_usb_android, list_smartsocket_usb_devices, list_usb_android_devices, AdbTunnel,
    };

    let direct = list_usb_android_devices().await;
    let daemon = list_smartsocket_usb_devices().await;
    println!("nusb: {direct:?}");
    println!("smartsocket: {daemon:?}");
    let serial = std::env::args().nth(1);
    if let Some(serial) = serial {
        let device = direct
            .into_iter()
            .flatten()
            .chain(daemon.into_iter().flatten())
            .find(|device| device.serial == serial)
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::NotFound, "USB serial not detected")
            })?;
        let key_dir = std::env::var_os("LOCALAPPDATA")
            .map_or_else(std::env::temp_dir, std::path::PathBuf::from)
            .join("PadDesk/host");
        match connect_usb_android(&device, &key_dir).await? {
            AdbTunnel::Direct(_) => println!("Tunnel opened via nusb Direct ADB"),
            AdbTunnel::Smartsocket(_) => println!("Tunnel opened via ADB smartsocket"),
        }
    }
    Ok(())
}

#[cfg(target_os = "android")]
fn main() {}
