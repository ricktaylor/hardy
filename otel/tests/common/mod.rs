// Fixtures shared between the integration-test binaries: a loopback TLS
// listener whose server certificate a generated CA signs, and an `https`
// OTLP export to it.
#![allow(dead_code, reason = "each test binary uses a subset of the fixtures")]

use std::{
    env::set_var,
    fs::write,
    io,
    net::{SocketAddr, TcpListener as StdTcpListener},
    path::Path,
    sync::Arc,
    time::Duration,
};

use hardy_otel::{LogLevel, init};
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use tempfile::tempdir;
use tokio::{
    net::TcpListener,
    runtime::Builder,
    spawn,
    task::{JoinHandle, spawn_blocking},
    time::timeout,
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{ServerConfig, pki_types::PrivatePkcs8KeyDer},
};
use tracing::info;

// The server certificate names `127.0.0.1`; `bind` writes the CA's
// certificate as PEM.
pub struct TlsListener {
    listener: StdTcpListener,
    acceptor: TlsAcceptor,
}

impl TlsListener {
    pub fn bind(ca_path: &Path) -> Self {
        let ca_key = KeyPair::generate().unwrap();
        let mut ca_params = CertificateParams::new(Vec::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        write(ca_path, ca_params.self_signed(&ca_key).unwrap().pem()).unwrap();

        let key = KeyPair::generate().unwrap();
        let cert = CertificateParams::new(vec!["127.0.0.1".to_string()])
            .unwrap()
            .signed_by(&key, &Issuer::new(ca_params, ca_key))
            .unwrap();
        let mut config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
            )
            .unwrap();
        config.alpn_protocols = vec![b"h2".to_vec()];

        let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        Self {
            listener,
            acceptor: TlsAcceptor::from(Arc::new(config)),
        }
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.listener.local_addr().unwrap()
    }

    // The task accepts one connection and yields the ALPN protocol its
    // handshake agreed.
    pub fn spawn_accept(self) -> JoinHandle<io::Result<Option<Vec<u8>>>> {
        let Self { listener, acceptor } = self;
        spawn(async move {
            let listener = TcpListener::from_std(listener)?;
            let (tcp, _) = listener.accept().await?;
            let stream = acceptor.accept(tcp).await?;
            Ok(stream.get_ref().1.alpn_protocol().map(<[u8]>::to_vec))
        })
    }
}

// Points `OTEL_EXPORTER_OTLP_ENDPOINT` at a `TlsListener` and `trust_var`
// at its CA's PEM file, exports a log record, and returns the ALPN
// protocol of the listener's handshake.
pub fn export_over_tls(trust_var: &str) -> Option<Vec<u8>> {
    let dir = tempdir().unwrap();
    let ca_path = dir.path().join("ca.pem");
    let listener = TlsListener::bind(&ca_path);
    // SAFETY: each binary calls this from its only test, before the
    // runtime starts, so no other thread reads the environment.
    unsafe {
        set_var(
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            format!("https://{}", listener.local_addr()),
        );
        set_var(trust_var, &ca_path);
    }

    let runtime = Builder::new_multi_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let handshake = listener.spawn_accept();
        let guard = init("tls-test", "0.0.0", LogLevel::default()).unwrap();
        info!("exported over TLS");
        let flush = spawn_blocking(move || guard.force_flush());
        // A regression bound only: the handshake completes during the
        // flush's first export.
        let alpn = timeout(Duration::from_secs(60), handshake)
            .await
            .expect("an exporter connects")
            .unwrap()
            .expect("the TLS handshake completes");
        flush.await.unwrap();
        alpn
    })
}
