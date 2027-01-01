use std::{
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use base64::{engine::general_purpose::STANDARD, Engine};
use nusb::{
    descriptors::TransferType,
    transfer::{Buffer, Bulk, EndpointDirection, In, Out},
    DeviceInfo, Endpoint, Speed,
};
use paddesk_protocol::LinkType;
use rand::rngs::OsRng;
use rsa::{
    pkcs1::DecodeRsaPrivateKey,
    pkcs8::{DecodePrivateKey, EncodePrivateKey, LineEnding},
    traits::PublicKeyParts,
    BigUint, Pkcs1v15Sign, RsaPrivateKey,
};
use tokio::{
    io::{self as async_io, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream},
    net::TcpStream,
    time::timeout,
};

const SERVER: &str = "127.0.0.1:5037";
const SERVICE: &str = "localabstract:paddesk_usb";
const LEGACY_VERSION: u32 = 0x0100_0000;
const VERSION: u32 = 0x0100_0001;
const MAX_DATA: usize = 256 * 1024;
// Bound the bulk write while reverse-direction input waits on this bridge.
const USB_WRITE: usize = 64 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(4);
const LOCAL_ID: u32 = 1;

const CNXN: u32 = u32::from_le_bytes(*b"CNXN");
const AUTH: u32 = u32::from_le_bytes(*b"AUTH");
const OPEN: u32 = u32::from_le_bytes(*b"OPEN");
const OKAY: u32 = u32::from_le_bytes(*b"OKAY");
const WRTE: u32 = u32::from_le_bytes(*b"WRTE");
const CLSE: u32 = u32::from_le_bytes(*b"CLSE");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbSpeed {
    Usb2,
    Usb3,
    Unknown,
}

impl UsbSpeed {
    pub fn link_type(self) -> LinkType {
        if self == Self::Usb3 {
            LinkType::Usb3
        } else {
            LinkType::Usb2
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbAndroidDevice {
    pub serial: String,
    pub vendor_id: Option<u16>,
    pub product_id: Option<u16>,
    pub manufacturer: Option<String>,
    pub product: Option<String>,
    pub speed: UsbSpeed,
    pub via_nusb: bool,
    pub adb_state: Option<String>,
}

fn adb_interface(device: &DeviceInfo) -> Option<u8> {
    device
        .interfaces()
        .find(|interface| {
            (
                interface.class(),
                interface.subclass(),
                interface.protocol(),
            ) == (0xff, 0x42, 1)
        })
        .map(nusb::InterfaceInfo::interface_number)
}

pub async fn list_usb_android_devices() -> io::Result<Vec<UsbAndroidDevice>> {
    Ok(nusb::list_devices()
        .await?
        .filter(|device| adb_interface(device).is_some())
        .map(|device| UsbAndroidDevice {
            serial: device.serial_number().unwrap_or_default().into(),
            vendor_id: Some(device.vendor_id()),
            product_id: Some(device.product_id()),
            manufacturer: device.manufacturer_string().map(str::to_owned),
            product: device.product_string().map(str::to_owned),
            speed: match device.speed() {
                Some(Speed::Super | Speed::SuperPlus) => UsbSpeed::Usb3,
                Some(Speed::Low | Speed::Full | Speed::High) => UsbSpeed::Usb2,
                _ => UsbSpeed::Unknown,
            },
            via_nusb: true,
            adb_state: None,
        })
        .collect())
}

/// Report physical devices known to the running local daemon.
pub async fn list_smartsocket_usb_devices() -> io::Result<Vec<UsbAndroidDevice>> {
    let known = list_usb_android_devices().await.unwrap_or_default();
    smartsocket_usb_devices(&known).await
}

/// Merge by serial, preserving physical metadata and daemon authorization state.
pub async fn discover_usb_android_devices() -> Vec<UsbAndroidDevice> {
    let mut devices = list_usb_android_devices().await.unwrap_or_default();
    let daemon = timeout(
        Duration::from_millis(800),
        smartsocket_usb_devices(&devices),
    )
    .await;
    for device in daemon.ok().and_then(Result::ok).unwrap_or_default() {
        if let Some(existing) = devices
            .iter_mut()
            .find(|found| found.serial == device.serial)
        {
            existing.adb_state = device.adb_state;
        } else {
            devices.push(device);
        }
    }
    devices
}

async fn smartsocket_usb_devices(known: &[UsbAndroidDevice]) -> io::Result<Vec<UsbAndroidDevice>> {
    timeout(IO_TIMEOUT, async {
        let list = host_query("host:devices-l").await?;
        let devices = list
            .lines()
            .filter_map(|line| {
                let mut fields = line.split_ascii_whitespace();
                let serial = fields.next()?.to_owned();
                let state = fields.next()?.to_owned();
                let mut product = None;
                let mut usb = false;
                for field in fields {
                    usb |= field.starts_with("usb:");
                    if let Some(model) = field.strip_prefix("model:") {
                        product = Some(model.replace('_', " "));
                    }
                }
                Some((
                    UsbAndroidDevice {
                        serial,
                        vendor_id: None,
                        product_id: None,
                        manufacturer: None,
                        product,
                        speed: UsbSpeed::Unknown,
                        via_nusb: false,
                        adb_state: Some(state),
                    },
                    usb,
                ))
            })
            .collect::<Vec<_>>();
        // Windows' ADB backend omits usb: paths. Match the OS enumeration,
        // or ask the daemon for its sole USB transport when available.
        let sole_usb = if devices
            .iter()
            .any(|(device, usb)| !usb && !known.iter().any(|found| found.serial == device.serial))
        {
            host_query("host-usb:get-serialno").await.ok()
        } else {
            None
        };
        Ok(devices
            .into_iter()
            .filter_map(|(device, usb)| {
                (usb || known.iter().any(|found| found.serial == device.serial)
                    || sole_usb.as_deref() == Some(device.serial.as_str()))
                .then_some(device)
            })
            .collect())
    })
    .await?
}

async fn host_query(query: &str) -> io::Result<String> {
    let mut socket = TcpStream::connect(SERVER).await?;
    request(&mut socket, query).await?;
    read_host_string(&mut socket).await
}

/// Open a physical Android tunnel. The local daemon is used if the OS won't
/// hand the ADB interface to nusb, or if only the daemon could enumerate it.
pub async fn connect_usb_android(
    device: &UsbAndroidDevice,
    key_dir: &Path,
) -> io::Result<AdbTunnel> {
    if device.serial.is_empty() {
        return Err(invalid("ADB device has no serial number"));
    }
    let failure = if device.via_nusb {
        match timeout(IO_TIMEOUT, claim(&device.serial)).await {
            Ok(Ok((reader, writer))) => {
                return connect_direct(reader, writer, key_dir)
                    .await
                    .map(AdbTunnel::Direct)
            }
            Ok(Err(error)) => Some(error),
            Err(error) => Some(error.into()),
        }
    } else {
        None
    };
    timeout(IO_TIMEOUT, async {
        let mut socket = TcpStream::connect(SERVER).await?;
        socket.set_nodelay(true)?;
        request(&mut socket, &format!("host:transport:{}", device.serial))
            .await
            .map_err(|error| io::Error::other(format!("selecting ADB transport: {error}")))?;
        request(&mut socket, SERVICE)
            .await
            .map_err(|error| io::Error::other(format!("opening {SERVICE}: {error}")))?;
        Ok(AdbTunnel::Smartsocket(socket))
    })
    .await?
    .map_err(|error: io::Error| {
        failure.map_or(error.to_string(), |failure| {
            format!("WinUSB/USB claim: {failure}; ADB smartsocket: {error}")
        })
    })
    .map_err(io::Error::other)
}

pub enum AdbTunnel {
    Direct(DuplexStream),
    Smartsocket(TcpStream),
}

impl AdbTunnel {
    pub fn into_stream(self) -> Box<dyn UsbByteStream> {
        match self {
            Self::Direct(stream) => Box::new(stream),
            Self::Smartsocket(stream) => Box::new(stream),
        }
    }
}

pub trait UsbByteStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> UsbByteStream for T {}

async fn request(
    socket: &mut (impl AsyncRead + AsyncWrite + Unpin),
    service: &str,
) -> io::Result<()> {
    let len = u16::try_from(service.len()).map_err(io::Error::other)?;
    socket
        .write_all(format!("{len:04X}{service}").as_bytes())
        .await?;
    let mut status = [0; 4];
    socket.read_exact(&mut status).await?;
    match &status {
        b"OKAY" => Ok(()),
        b"FAIL" => Err(io::Error::other(read_host_string(socket).await?)),
        _ => Err(invalid("invalid ADB smartsocket status")),
    }
}

async fn read_host_string(socket: &mut (impl AsyncRead + Unpin)) -> io::Result<String> {
    let mut size = [0; 4];
    socket.read_exact(&mut size).await?;
    if !size.iter().all(u8::is_ascii_hexdigit) {
        return Err(invalid("invalid ADB smartsocket length"));
    }
    let length = usize::from_str_radix(str::from_utf8(&size).map_err(io::Error::other)?, 16)
        .map_err(io::Error::other)?;
    let mut content = vec![0; length];
    socket.read_exact(&mut content).await?;
    String::from_utf8(content).map_err(io::Error::other)
}

async fn claim(serial: &str) -> io::Result<(BulkRead, BulkWrite)> {
    let (info, number) = nusb::list_devices()
        .await?
        .find_map(|device| {
            (device.serial_number() == Some(serial))
                .then(|| adb_interface(&device))
                .flatten()
                .map(|number| (device, number))
        })
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "ADB interface missing"))?;
    let device = info.open().await?;
    let (input, output) = {
        let config = device.active_configuration().map_err(io::Error::other)?;
        let interface = config
            .interface_alt_settings()
            .find(|descriptor| {
                descriptor.interface_number() == number && descriptor.alternate_setting() == 0
            })
            .ok_or_else(|| invalid("ADB interface descriptor missing"))?;
        let endpoint = |direction| {
            interface.endpoints().find(|endpoint| {
                endpoint.transfer_type() == TransferType::Bulk && endpoint.direction() == direction
            })
        };
        let input = endpoint(In::DIR);
        let output = endpoint(Out::DIR);
        (
            input
                .ok_or_else(|| invalid("ADB Bulk IN endpoint missing"))?
                .address(),
            output
                .ok_or_else(|| invalid("ADB Bulk OUT endpoint missing"))?
                .address(),
        )
    };
    let interface = device.claim_interface(number).await?;
    Ok((
        BulkRead(interface.endpoint(input)?),
        BulkWrite(interface.endpoint(output)?),
    ))
}

struct BulkRead(Endpoint<Bulk, In>);
struct BulkWrite(Endpoint<Bulk, Out>);

#[derive(Debug, PartialEq, Eq)]
struct AdbHeader {
    command: u32,
    arg0: u32,
    arg1: u32,
    length: u32,
    checksum: u32,
}

impl AdbHeader {
    fn new(command: u32, arg0: u32, arg1: u32, payload: &[u8], version: u32) -> Self {
        Self {
            command,
            arg0,
            arg1,
            length: payload.len() as u32,
            checksum: if version == LEGACY_VERSION {
                checksum(payload)
            } else {
                0
            },
        }
    }

    fn encode(&self) -> [u8; 24] {
        let mut bytes = [0; 24];
        for (word, value) in bytes.as_chunks_mut::<4>().0.iter_mut().zip([
            self.command,
            self.arg0,
            self.arg1,
            self.length,
            self.checksum,
            !self.command,
        ]) {
            word.copy_from_slice(&value.to_le_bytes());
        }
        bytes
    }

    fn decode(bytes: &[u8]) -> io::Result<Self> {
        let bytes: [u8; 24] = bytes.try_into().map_err(io::Error::other)?;
        let words: [[u8; 4]; 6] = bytes.as_chunks::<4>().0.try_into().unwrap();
        let [command, arg0, arg1, length, checksum, magic] = words.map(u32::from_le_bytes);
        if magic != !command || length as usize > MAX_DATA {
            return Err(invalid("invalid ADB header"));
        }
        Ok(Self {
            command,
            arg0,
            arg1,
            length,
            checksum,
        })
    }
}

fn checksum(bytes: &[u8]) -> u32 {
    bytes.iter().map(|&byte| u32::from(byte)).sum()
}

impl BulkRead {
    async fn receive(&mut self, version: Option<u32>) -> io::Result<(AdbHeader, Buffer)> {
        let header = AdbHeader::decode(&self.read(24).await?)?;
        let length = header.length as usize;
        let payload = if length == 0 {
            Buffer::new(0)
        } else {
            self.read(length).await?
        };
        // adbd may already skip checksums on AUTH after seeing our CNXN.
        let check = match version {
            Some(version) => version == LEGACY_VERSION,
            None if header.command == CNXN => header.arg0 == LEGACY_VERSION,
            None => header.checksum != 0,
        };
        if check && header.checksum != checksum(&payload) {
            return Err(invalid("invalid ADB checksum"));
        }
        Ok((header, payload))
    }

    async fn read(&mut self, length: usize) -> io::Result<Buffer> {
        let packet = self.0.max_packet_size();
        let requested = length.div_ceil(packet) * packet;
        let buffer = self.0.allocate(requested);
        self.0.submit(buffer);
        let completion = self.0.next_complete().await;
        completion.status?;
        if completion.buffer.len() != length {
            return Err(invalid("short or oversized ADB USB transfer"));
        }
        Ok(completion.buffer)
    }
}

impl BulkWrite {
    async fn send(
        &mut self,
        command: u32,
        arg0: u32,
        arg1: u32,
        payload: &[u8],
        version: u32,
    ) -> io::Result<()> {
        let header = AdbHeader::new(command, arg0, arg1, payload, version).encode();
        self.write(&header).await?;
        if !payload.is_empty() {
            self.write(payload).await?;
            // adbd reads USB in packet multiples and uses a short packet to
            // terminate each host payload (AOSP docs/dev/zero_length_packet.md).
            if payload.len().is_multiple_of(self.0.max_packet_size()) {
                self.write(&[]).await?;
            }
        }
        Ok(())
    }

    async fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        let mut buffer = self.0.allocate(bytes.len());
        buffer.extend_from_slice(bytes);
        self.0.submit(buffer);
        let completion = self.0.next_complete().await;
        completion.status?;
        if completion.actual_len != bytes.len() {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "short ADB USB write",
            ));
        }
        Ok(())
    }
}

async fn connect_direct(
    mut read: BulkRead,
    mut write: BulkWrite,
    key_dir: &Path,
) -> io::Result<DuplexStream> {
    let key_dir = key_dir.to_owned();
    let (remote, version, max_data) = timeout(Duration::from_secs(60), async {
        // Advertise support for checksum negotiation, but fill the initial
        // checksum for legacy peers until their CNXN advertises a version.
        write
            .send(
                CNXN,
                VERSION,
                MAX_DATA as u32,
                b"host::features=stat_v2\0",
                LEGACY_VERSION,
            )
            .await?;
        let mut key = None;
        let mut sent_public = false;
        let (version, max_data) = loop {
            let (packet, data) = read.receive(None).await?;
            match packet.command {
                CNXN if packet.arg0 >= LEGACY_VERSION && packet.arg1 != 0 => {
                    break (
                        packet.arg0.min(VERSION),
                        (packet.arg1 as usize).min(USB_WRITE),
                    );
                }
                AUTH if packet.arg0 == 1 && data.len() == 20 && !sent_public => {
                    let (kind, proof) = if let Some(key) = &key {
                        sent_public = true;
                        (3, adb_public(key)?)
                    } else {
                        let key_path = key_dir.clone();
                        let private = tokio::task::spawn_blocking(move || load_key(&key_path))
                            .await
                            .map_err(io::Error::other)??;
                        let signature = private
                            .sign_with_rng(&mut OsRng, Pkcs1v15Sign::new::<sha1::Sha1>(), &data)
                            .map_err(io::Error::other)?;
                        key = Some(private);
                        (2, signature)
                    };
                    write.send(AUTH, kind, 0, &proof, LEGACY_VERSION).await?;
                }
                _ => return Err(invalid("unexpected ADB CNXN/AUTH response")),
            }
        };
        let service = format!("{SERVICE}\0");
        write
            .send(OPEN, LOCAL_ID, 0, service.as_bytes(), version)
            .await?;
        let (response, _) = read.receive(Some(version)).await?;
        if response.command != OKAY || response.arg1 != LOCAL_ID || response.arg0 == 0 {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                "paddesk_usb is not listening",
            ));
        }
        Ok((response.arg0, version, max_data))
    })
    .await??;

    // Buffer a negotiated ADB payload, or 64 KiB for peers with small payload limits.
    let (stream, bridge) = async_io::duplex(max_data.max(64 * 1024));
    tokio::spawn(async move {
        if let Err(error) = run_bridge(read, write, bridge, remote, version, max_data).await {
            tracing::debug!(%error, "ADB Bulk tunnel stopped");
        }
    });
    Ok(stream)
}

async fn run_bridge(
    mut read: BulkRead,
    mut write: BulkWrite,
    stream: DuplexStream,
    remote: u32,
    version: u32,
    max_data: usize,
) -> io::Result<()> {
    let (mut local_read, mut local_write) = async_io::split(stream);
    let mut outgoing = vec![0; max_data];
    let operation = async {
        let mut awaiting_ack = false;
        let mut deadline = tokio::time::Instant::now();
        loop {
            // Preserve the partially completed USB read when a local write wins.
            let inbound = read.receive(Some(version));
            tokio::pin!(inbound);
            let (header, payload) = loop {
                tokio::select! {
                    response = &mut inbound => break response?,
                    _ = tokio::time::sleep_until(deadline), if awaiting_ack => {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "ADB WRTE acknowledgement timed out"));
                    }
                    length = local_read.read(&mut outgoing), if !awaiting_ack => {
                        let length = length?;
                        if length == 0 {
                            return Ok(());
                        }
                        timeout(IO_TIMEOUT, write.send(WRTE, LOCAL_ID, remote, &outgoing[..length], version)).await??;
                        awaiting_ack = true;
                        deadline = tokio::time::Instant::now() + IO_TIMEOUT;
                    }
                }
            };
            if header.arg0 != remote || header.arg1 != LOCAL_ID {
                return Err(invalid("ADB stream ID mismatch"));
            }
            match header.command {
                OKAY if awaiting_ack && payload.is_empty() => awaiting_ack = false,
                WRTE => {
                    timeout(IO_TIMEOUT, local_write.write_all(&payload)).await??;
                    timeout(IO_TIMEOUT, write.send(OKAY, LOCAL_ID, remote, &[], version)).await??;
                }
                CLSE => return Ok(()),
                _ => return Err(invalid("unexpected ADB tunnel packet")),
            }
        }
    }.await;
    let _ = timeout(
        Duration::from_millis(250),
        write.send(CLSE, LOCAL_ID, remote, &[], version),
    )
    .await;
    operation
}

fn load_key(dir: &Path) -> io::Result<RsaPrivateKey> {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    let existing = home.map(|home| PathBuf::from(home).join(".android/adbkey"));
    let path = dir.join("adbkey");
    for candidate in existing.iter().chain(std::iter::once(&path)) {
        match fs::read_to_string(candidate) {
            Ok(pem) => {
                return RsaPrivateKey::from_pkcs8_pem(&pem)
                    .or_else(|_| RsaPrivateKey::from_pkcs1_pem(&pem))
                    .map_err(io::Error::other)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
    }
    fs::create_dir_all(dir)?;
    let key = RsaPrivateKey::new(&mut OsRng, 2048).map_err(io::Error::other)?;
    let pem = key.to_pkcs8_pem(LineEnding::LF).map_err(io::Error::other)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    io::Write::write_all(&mut file, pem.as_bytes())?;
    file.as_file().sync_all()?;
    match file.persist_noclobber(&path) {
        Ok(_) => Ok(key),
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
            RsaPrivateKey::from_pkcs8_pem(&fs::read_to_string(path)?).map_err(io::Error::other)
        }
        Err(error) => Err(error.error),
    }
}

fn adb_public(key: &RsaPrivateKey) -> io::Result<Vec<u8>> {
    let modulus = key.n().to_bytes_le();
    let mut exponent = key.e().to_bytes_le();
    if exponent.len() > 4 {
        return Err(invalid("invalid ADB RSA exponent"));
    }
    exponent.resize(4, 0);
    if modulus.len() != 256 {
        return Err(invalid("ADB requires a 2048-bit RSA key"));
    }
    // Android's public key container stores the modulus and its Montgomery
    // parameters in little endian (libcrypto_utils/android_pubkey.cpp).
    let low = u32::from_le_bytes(modulus[..4].try_into().unwrap());
    let mut inverse = 1u32;
    for _ in 0..5 {
        inverse = inverse.wrapping_mul(2u32.wrapping_sub(low.wrapping_mul(inverse)));
    }
    let rr = ((BigUint::from(1u8) << 4096usize) % key.n()).to_bytes_le();
    let mut public = [0; 524];
    public[..4].copy_from_slice(&64u32.to_le_bytes());
    public[4..8].copy_from_slice(&inverse.wrapping_neg().to_le_bytes());
    public[8..264].copy_from_slice(&modulus);
    public[264..264 + rr.len()].copy_from_slice(&rr);
    public[520..].copy_from_slice(&exponent);
    Ok(format!("{} PadDesk@host\0", STANDARD.encode(public)).into_bytes())
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adb_header_layout_checksum_magic_and_limits() {
        let bytes = AdbHeader::new(WRTE, 1, 2, b"ab", LEGACY_VERSION).encode();
        assert_eq!(
            bytes,
            [
                b'W', b'R', b'T', b'E', 1, 0, 0, 0, 2, 0, 0, 0, 2, 0, 0, 0, 195, 0, 0, 0, !b'W',
                !b'R', !b'T', !b'E'
            ]
        );
        assert_eq!(AdbHeader::decode(&bytes).unwrap().checksum, 195);
        assert_eq!(AdbHeader::new(WRTE, 1, 2, b"ab", VERSION).checksum, 0);
        let mut corrupt = bytes;
        corrupt[23] ^= 1;
        assert!(AdbHeader::decode(&corrupt).is_err());
        corrupt = bytes;
        corrupt[12..16].copy_from_slice(&((MAX_DATA + 1) as u32).to_le_bytes());
        assert!(AdbHeader::decode(&corrupt).is_err());
        assert!(AdbHeader::decode(&bytes[..23]).is_err());
    }

    #[tokio::test]
    async fn smartsocket_handoff_and_fail_payload() {
        let (mut client, mut daemon) = async_io::duplex(64);
        let host = async {
            request(&mut client, "host:transport:882a0935")
                .await
                .unwrap();
            request(&mut client, SERVICE).await.unwrap();
            let mut raw = [0; 4];
            client.read_exact(&mut raw).await.unwrap();
            assert_eq!(&raw, b"mux!");
        };
        let server = async {
            let mut transport = [0; 27];
            daemon.read_exact(&mut transport).await.unwrap();
            assert_eq!(&transport, b"0017host:transport:882a0935");
            daemon.write_all(b"OKAY").await.unwrap();
            let mut service = [0; 29];
            daemon.read_exact(&mut service).await.unwrap();
            assert_eq!(&service, b"0019localabstract:paddesk_usb");
            daemon.write_all(b"OKAYmux!").await.unwrap();
        };
        timeout(IO_TIMEOUT, async {
            tokio::join!(host, server);
        })
        .await
        .unwrap();

        let (mut client, mut daemon) = async_io::duplex(64);
        let host = async {
            let error = request(&mut client, SERVICE).await.unwrap_err();
            assert_eq!(error.to_string(), "not listening");
        };
        let server = async {
            let mut service = [0; 29];
            daemon.read_exact(&mut service).await.unwrap();
            daemon.write_all(b"FAIL000Dnot listening").await.unwrap();
        };
        timeout(IO_TIMEOUT, async {
            tokio::join!(host, server);
        })
        .await
        .unwrap();
    }
}
