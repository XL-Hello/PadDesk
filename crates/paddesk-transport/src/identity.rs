use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rcgen::{CertificateParams, KeyPair, PKCS_ED25519};
use ring::{digest, hmac, rand};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};
use serde::{Deserialize, Serialize};

pub type DeviceId = [u8; 16];
pub type DiscoveryId = [u8; 8];
pub type Fingerprint = [u8; 32];

pub(crate) const SERVER_NAME: &str = "paddesk.local";

#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Hex(#[from] hex::FromHexError),
    #[error(transparent)]
    Certificate(#[from] rcgen::Error),
    #[error("operating system random-number generator failed")]
    Random,
    #[error("certificate fingerprint differs from the device pin")]
    PinMismatch,
    #[error("expected exactly six ASCII digits")]
    InvalidPin,
}

pub struct Identity {
    certificate: CertificateDer<'static>,
    private_key: PrivatePkcs8KeyDer<'static>,
}

#[derive(Serialize, Deserialize)]
struct IdentityFile {
    certificate_der: String,
    private_key_pkcs8: String,
}

impl Identity {
    /// Generates credentials only if the path is absent. Concurrent first runs
    /// converge on the same identity, and malformed credentials fail closed.
    pub fn load_or_create(path: impl AsRef<Path>) -> Result<Self, IdentityError> {
        let path = path.as_ref();
        match fs::read(path) {
            Ok(bytes) => return Self::decode(&bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }

        let key = KeyPair::generate_for(&PKCS_ED25519)?;
        let certificate =
            CertificateParams::new(vec![SERVER_NAME.to_owned()])?.self_signed(&key)?;
        let identity = IdentityFile {
            certificate_der: hex::encode(certificate.der()),
            private_key_pkcs8: hex::encode(key.serialized_der()),
        };
        let document = serde_json::to_vec_pretty(&identity)?;
        let temporary = write_temp(path, &document)?;
        match temporary.persist_noclobber(path) {
            Ok(_) => Self::decode(&document),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                Self::decode(&fs::read(path)?)
            }
            Err(error) => Err(error.error.into()),
        }
    }

    fn decode(bytes: &[u8]) -> Result<Self, IdentityError> {
        let identity: IdentityFile = serde_json::from_slice(bytes)?;
        Ok(Self {
            certificate: CertificateDer::from(hex::decode(identity.certificate_der)?),
            private_key: PrivatePkcs8KeyDer::from(hex::decode(identity.private_key_pkcs8)?),
        })
    }

    pub fn device_id(&self) -> DeviceId {
        device_id(self.fingerprint())
    }

    pub fn fingerprint(&self) -> Fingerprint {
        fingerprint(&self.certificate)
    }

    pub fn discovery_id(&self) -> DiscoveryId {
        discovery_id(self.device_id())
    }

    pub(crate) fn credentials(&self) -> (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) {
        (
            vec![self.certificate.clone()],
            self.private_key.clone_key().into(),
        )
    }
}

pub(crate) fn fingerprint(certificate: &CertificateDer<'_>) -> Fingerprint {
    digest::digest(&digest::SHA256, certificate.as_ref())
        .as_ref()
        .try_into()
        .expect("SHA-256 returns 32 bytes")
}

/// Full IDs in Hello messages are the first 16 bytes of the certificate hash.
/// Discovery uses the first 8 bytes. Authentication always pins all 32 bytes.
pub fn device_id(fingerprint: Fingerprint) -> DeviceId {
    fingerprint[..16].try_into().expect("16-byte prefix")
}

pub fn discovery_id(id: DeviceId) -> DiscoveryId {
    id[..8].try_into().expect("8-byte prefix")
}

#[derive(Clone, Debug)]
pub struct TrustStore {
    path: PathBuf,
}

impl TrustStore {
    /// The path should be in this user's application data directory.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn lookup(&self, id: DeviceId) -> Result<Option<Fingerprint>, IdentityError> {
        self.read()?
            .remove(&hex::encode(id))
            .map(decode_fingerprint)
            .transpose()
    }

    /// Record an already authenticated certificate. Existing pins are immutable.
    pub fn pin(&self, id: DeviceId, sha256: Fingerprint) -> Result<(), IdentityError> {
        if device_id(sha256) != id {
            return Err(IdentityError::PinMismatch);
        }

        let _lock = self.lock()?;
        let mut pins = self.read()?;
        let id = hex::encode(id);
        if let Some(existing) = pins.get(&id) {
            return if decode_fingerprint(existing)? == sha256 {
                Ok(())
            } else {
                Err(IdentityError::PinMismatch)
            };
        }
        pins.insert(id, hex::encode(sha256));
        self.write(&pins)
    }

    pub fn device_ids(&self) -> Result<Vec<DeviceId>, IdentityError> {
        self.read()?
            .into_iter()
            .map(|(key, value)| {
                let id = device_id(decode_fingerprint(value)?);
                if key != hex::encode(id) {
                    return Err(IdentityError::PinMismatch);
                }
                Ok(id)
            })
            .collect()
    }

    pub fn revoke(&self, id: DeviceId) -> Result<bool, IdentityError> {
        let _lock = self.lock()?;
        let mut pins = self.read()?;
        if pins.remove(&hex::encode(id)).is_none() {
            return Ok(false);
        }
        self.write(&pins)?;
        Ok(true)
    }

    fn lock(&self) -> Result<fs::File, IdentityError> {
        let mut lock_name = self.path.as_os_str().to_owned();
        lock_name.push(".lock");
        create_parent(&self.path)?;
        let lock = OpenOptions::new()
            .write(true)
            .read(true)
            .create(true)
            .truncate(false)
            .open(lock_name)?;
        lock.lock()?;
        Ok(lock)
    }

    fn write(&self, pins: &BTreeMap<String, String>) -> Result<(), IdentityError> {
        let temporary = write_temp(&self.path, &serde_json::to_vec_pretty(pins)?)?;
        temporary.persist(&self.path).map_err(|error| error.error)?;
        Ok(())
    }

    fn read(&self) -> Result<BTreeMap<String, String>, IdentityError> {
        match fs::read(&self.path) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn discovery_pin(
        &self,
        id: DiscoveryId,
    ) -> Result<Option<Fingerprint>, IdentityError> {
        let prefix = hex::encode(id);
        let mut result = None;
        for (key, value) in self.read()? {
            if key.starts_with(&prefix) {
                let pin = decode_fingerprint(value)?;
                if key != hex::encode(device_id(pin)) || result.replace(pin).is_some() {
                    return Err(IdentityError::PinMismatch);
                }
            }
        }
        Ok(result)
    }

    pub(crate) fn check(&self, sha256: Fingerprint) -> Result<bool, IdentityError> {
        match self.lookup(device_id(sha256))? {
            Some(pin) if pin == sha256 => Ok(true),
            Some(_) => Err(IdentityError::PinMismatch),
            None => Ok(false),
        }
    }
}

fn decode_fingerprint(encoded: impl AsRef<[u8]>) -> Result<Fingerprint, IdentityError> {
    let mut result = [0; 32];
    hex::decode_to_slice(encoded, &mut result)?;
    Ok(result)
}

fn create_parent(path: &Path) -> io::Result<&Path> {
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    Ok(parent)
}

fn write_temp(path: &Path, bytes: &[u8]) -> io::Result<tempfile::NamedTempFile> {
    let mut file = tempfile::NamedTempFile::new_in(create_parent(path)?)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    Ok(file)
}

/// The PIN proofs use separate sender roles and TLS exporter material to bind
/// the one-time challenge to the mutually authenticated TLS transcript.
/// For first use on networks with an active impersonator, provision a
/// verified full fingerprint out of band. A PIN HMAC is not a PAKE.
#[derive(Clone, Copy)]
pub enum ProofSender {
    Host,
    Client,
}

pub fn pin_proof(
    pin: &str,
    nonce: &[u8; 16],
    exporter: &[u8; 32],
    sender: ProofSender,
) -> Result<[u8; 32], IdentityError> {
    let (key, challenge) = pin_hmac(pin, nonce, exporter, sender)?;
    Ok(hmac::sign(&key, &challenge)
        .as_ref()
        .try_into()
        .expect("SHA-256 HMAC returns 32 bytes"))
}

pub fn verify_pin_proof(
    pin: &str,
    nonce: &[u8; 16],
    exporter: &[u8; 32],
    sender: ProofSender,
    proof: &[u8; 32],
) -> Result<bool, IdentityError> {
    let (key, challenge) = pin_hmac(pin, nonce, exporter, sender)?;
    Ok(hmac::verify(&key, &challenge, proof).is_ok())
}

fn pin_hmac(
    pin: &str,
    nonce: &[u8; 16],
    exporter: &[u8; 32],
    sender: ProofSender,
) -> Result<(hmac::Key, [u8; 49]), IdentityError> {
    if pin.len() != 6 || !pin.as_bytes().iter().all(u8::is_ascii_digit) {
        return Err(IdentityError::InvalidPin);
    }
    let key = hmac::Key::new(hmac::HMAC_SHA256, pin.as_bytes());
    let mut challenge = [0; 49];
    challenge[..16].copy_from_slice(nonce);
    challenge[16..48].copy_from_slice(exporter);
    challenge[48] = match sender {
        ProofSender::Host => 0,
        ProofSender::Client => 1,
    };
    Ok((key, challenge))
}

pub(crate) fn random_bytes(output: &mut [u8]) -> Result<(), IdentityError> {
    use rand::SecureRandom;
    rand::SystemRandom::new()
        .fill(output)
        .map_err(|_| IdentityError::Random)
}

pub(crate) fn random_pin() -> Result<String, IdentityError> {
    const RANGE: u32 = 1_000_000;
    loop {
        let mut sample = [0; 4];
        random_bytes(&mut sample)?;
        let sample = u32::from_le_bytes(sample);
        if sample < u32::MAX - u32::MAX % RANGE {
            return Ok(format!("{:06}", sample % RANGE));
        }
    }
}

#[derive(Debug)]
pub(crate) struct TofuVerifier {
    pub trust: TrustStore,
    pub expected_id: Option<DiscoveryId>,
    pub provider: Arc<rustls::crypto::CryptoProvider>,
}

impl TofuVerifier {
    fn check_certificate(
        &self,
        certificate: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
    ) -> Result<(), rustls::Error> {
        if !intermediates.is_empty() {
            return Err(rustls::Error::General(
                "PadDesk expects one leaf certificate".into(),
            ));
        }
        let sha256 = fingerprint(certificate);
        let valid = || -> Result<(), IdentityError> {
            self.trust.check(sha256)?;
            if let Some(expected_id) = self.expected_id {
                if discovery_id(device_id(sha256)) != expected_id
                    || self
                        .trust
                        .discovery_pin(expected_id)?
                        .is_some_and(|pin| pin != sha256)
                {
                    return Err(IdentityError::PinMismatch);
                }
            }
            Ok(())
        };
        valid().map_err(|error| rustls::Error::General(error.to_string()))
    }

    fn verify_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        if dss.scheme != SignatureScheme::ED25519 {
            return Err(rustls::Error::General(
                "PadDesk requires Ed25519 certificate signatures".into(),
            ));
        }
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }
}

impl ServerCertVerifier for TofuVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        self.check_certificate(end_entity, intermediates)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("PadDesk requires TLS 1.3".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.verify_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

impl ClientCertVerifier for TofuVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        self.check_certificate(end_entity, intermediates)?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        ServerCertVerifier::verify_tls12_signature(self, message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.verify_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        ServerCertVerifier::supported_verify_schemes(self)
    }
}
