//! The one way the gateway makes HTTPS connections.

use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use hyper_util::client::proxy::matcher::{Intercept, Matcher};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{VerifierBuilderError, WebPkiServerVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use tokio_tungstenite::tungstenite::http::Uri;

/// Whom the gateway trusts: Mozilla's certificates, those Node's variable for
/// more of them names, and this machine's, as a company's own may only be there.
pub fn tls() -> Result<Arc<ClientConfig>, String> {
    static READ: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();
    let extra = || std::env::var_os("NODE_EXTRA_CA_CERTS");
    READ.get_or_init(|| tls_with(extra().as_deref().map(Path::new), machines))
        .clone()
}

fn machines() -> Vec<CertificateDer<'static>> {
    rustls_native_certs::load_native_certs().certs
}

fn tls_with(extra: Option<&Path>, machines: Certificates) -> Result<Arc<ClientConfig>, String> {
    let mut roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    if let Some(file) = extra {
        roots.add_parsable_certificates(extra_certificates(file));
    }
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let trust = Trust {
        known: verifier(roots.clone(), Arc::clone(&provider)).map_err(|error| error.to_string())?,
        all: OnceLock::new(),
        roots,
        machines,
        provider: Arc::clone(&provider),
    };
    let config =
        ClientConfig::builder_with_provider(provider).with_safe_default_protocol_versions();
    Ok(Arc::new(
        config
            .map_err(|error| error.to_string())?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(trust))
            .with_no_client_auth(),
    ))
}

type Certificates = fn() -> Vec<CertificateDer<'static>>;
type Verifier = Result<Arc<WebPkiServerVerifier>, VerifierBuilderError>;

fn verifier(roots: RootCertStore, provider: Arc<CryptoProvider>) -> Verifier {
    WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider).build()
}

/// Checks servers as rustls does by itself, but reads this machine's
/// certificates only for a server that is not trusted without them: on a Mac
/// that takes longer than all else at the start.
#[derive(Debug)]
struct Trust {
    known: Arc<WebPkiServerVerifier>,
    /// With this machine's certificates, once they were needed.
    all: OnceLock<Option<Arc<WebPkiServerVerifier>>>,
    roots: RootCertStore,
    machines: Certificates,
    provider: Arc<CryptoProvider>,
}

impl Trust {
    fn all(&self) -> Option<&Arc<WebPkiServerVerifier>> {
        let all = self.all.get_or_init(|| {
            let mut roots = self.roots.clone();
            roots.add_parsable_certificates((self.machines)());
            verifier(roots, Arc::clone(&self.provider)).ok()
        });
        all.as_ref()
    }
}

impl ServerCertVerifier for Trust {
    fn verify_server_cert(
        &self,
        server: &CertificateDer<'_>,
        between: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let known = self
            .known
            .verify_server_cert(server, between, name, ocsp, now);
        known.or_else(|error| {
            self.all().map_or(Err(error), |all| {
                all.verify_server_cert(server, between, name, ocsp, now)
            })
        })
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        server: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.known.verify_tls12_signature(message, server, signed)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        server: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.known.verify_tls13_signature(message, server, signed)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.known.supported_verify_schemes()
    }
}

/// The certificates of a PEM file; none when it cannot be read.
fn extra_certificates(file: &Path) -> Vec<CertificateDer<'static>> {
    use rustls::pki_types::pem::PemObject as _;
    CertificateDer::pem_file_iter(file)
        .into_iter()
        .flatten()
        .flatten()
        .collect()
}

/// A client that gives up on a server that does not answer. Like Node's own it
/// uses the environment's proxy only when told to.
pub fn client() -> Result<reqwest::Client, String> {
    built(builder()?)
}

/// A client for a question whose first answer counts, wherever it points to.
/// It speaks the HTTP that a WebSocket starts with.
pub fn asking_client() -> Result<reqwest::Client, String> {
    let once = reqwest::redirect::Policy::none();
    built(builder()?.http1_only().redirect(once))
}

/// A client that takes what it sends to another address only on the same host,
/// and never from https to http: what it sends is secret.
pub fn client_within_host() -> Result<reqwest::Client, String> {
    let within = reqwest::redirect::Policy::custom(|attempt| {
        let (to, before) = (attempt.url(), attempt.previous());
        let same = before.last().is_some_and(|from| {
            from.host() == to.host() && (from.scheme() == to.scheme() || to.scheme() == "https")
        });
        // After the others the request would go on without its body.
        let whole = [307, 308].contains(&attempt.status().as_u16());
        if same && whole && before.len() < 10 {
            attempt.follow()
        } else {
            attempt.stop()
        }
    });
    built(builder()?.redirect(within))
}

/// A client for answers that may take hours, and for streams that may have
/// nothing to say for as long. That the server is gone shows all the same.
pub fn patient_client() -> Result<reqwest::Client, String> {
    let proxies = Proxies::of_environment();
    let builder = builder_with(proxies, Duration::from_secs(10), None)?;
    built(builder.tcp_keepalive(Duration::from_secs(60)))
}

/// Asks a server on this machine for `url`, whatever it answers: a page of its
/// own, or the way to another, is not for the gateway to follow.
pub async fn knock(url: url::Url) -> Result<(), String> {
    let once = reqwest::redirect::Policy::none();
    // No proxy, not even to find out whether it is one that can be used.
    let (connect, read) = (Duration::from_secs(10), Some(Duration::from_secs(60)));
    let client = builder_with(Proxies::default(), connect, read)?;
    let client = built(client.redirect(once))?;
    let answer = client.get(url).send().await;
    // The address carries what signs in, which is not for a terminal to show.
    answer
        .map(drop)
        .map_err(|error| because(&error.without_url()))
}

fn built(builder: reqwest::ClientBuilder) -> Result<reqwest::Client, String> {
    builder.build().map_err(|error| because(&error))
}

/// The proxies to use. As Node does, the gateway heeds those the environment
/// names only when `NODE_USE_ENV_PROXY` says so.
#[derive(Clone, Debug, Default)]
pub struct Proxies {
    http: Option<String>,
    https: Option<String>,
    direct: Vec<Direct>,
}

/// What `NO_PROXY` names: a host and all below it, or only those below it.
#[derive(Clone, Debug)]
struct Direct {
    host: String,
    port: Option<u16>,
    only_below: bool,
}

impl Direct {
    fn read(entry: &str) -> Self {
        // An IPv6 address has colons of its own, and brackets before a port.
        let alone = |host: &str| !host.contains(':') || host.ends_with(']');
        let split = entry.rsplit_once(':').filter(|(host, _)| alone(host));
        let with_port = split.and_then(|(host, port)| Some((host, port.parse().ok()?)));
        let (host, port) = with_port.map_or((entry, None), |(host, port)| (host, Some(port)));
        let only_below = host.starts_with('*');
        let host = host.strip_prefix('*').unwrap_or(host);
        let host = host.strip_prefix('.').unwrap_or(host);
        Self {
            host: bare(host.strip_suffix('.').unwrap_or(host)).to_lowercase(),
            port,
            only_below,
        }
    }

    fn names(&self, host: &str, port: u16) -> bool {
        let below = || {
            let above = host.strip_suffix(&*self.host);
            above.is_some_and(|above| above.ends_with('.'))
        };
        let named = (host == self.host && !self.only_below) || below();
        named && self.port.is_none_or(|only| only == port)
    }
}

/// A host without the brackets an IPv6 address has in a URL.
pub fn bare(host: &str) -> &str {
    host.trim_start_matches('[').trim_end_matches(']')
}

impl Proxies {
    /// Those this process's environment names.
    pub fn of_environment() -> Self {
        Self::of(|name| std::env::var(name).ok())
    }

    pub(crate) fn of(variable: impl Fn(&str) -> Option<String>) -> Self {
        if variable("NODE_USE_ENV_PROXY").as_deref() != Some("1") {
            return Self::default();
        }
        let either = |name: &str| variable(name).or_else(|| variable(&name.to_uppercase()));
        let named = |name| either(name).filter(|proxy| !proxy.is_empty());
        let http = named("http_proxy");
        let direct = either("no_proxy").unwrap_or_default();
        let direct = direct.split(|c: char| c == ',' || c.is_whitespace());
        if direct.clone().any(|entry| entry == "*") {
            return Self::default();
        }
        Self {
            https: named("https_proxy").or_else(|| http.clone()),
            http,
            direct: direct
                .filter(|entry| !entry.is_empty())
                .map(Direct::read)
                .collect(),
        }
    }

    fn chosen(&self, secure: bool, host: &str, port: u16) -> Option<&str> {
        let host = bare(host).to_lowercase();
        let proxy = if secure { &self.https } else { &self.http };
        let direct = self.direct.iter().any(|direct| direct.names(&host, port));
        proxy.as_deref().filter(|_| !direct)
    }

    /// The proxy that leads to `host`, if one is to be used.
    pub fn proxy(&self, secure: bool, host: &str, port: u16) -> Result<Option<Intercept>, String> {
        self.chosen(secure, host, port).map(read_proxy).transpose()
    }

    fn set(self, builder: reqwest::ClientBuilder) -> Result<reqwest::ClientBuilder, String> {
        for proxy in [&self.http, &self.https].into_iter().flatten() {
            read_proxy(proxy)?;
        }
        let choose = move |url: &reqwest::Url| {
            let port = url.port_or_known_default().unwrap_or_default();
            let chosen = self.chosen(url.scheme() == "https", url.host_str()?, port);
            chosen.map(str::to_owned)
        };
        Ok(builder.no_proxy().proxy(reqwest::Proxy::custom(choose)))
    }
}

/// A proxy as its address and who to be there.
fn read_proxy(proxy: &str) -> Result<Intercept, String> {
    let wrong = || "the proxy has to be an http or https address".to_owned();
    let read = Matcher::builder().all(proxy).build_strict();
    let anywhere = Uri::from_static("http://h/");
    let proxy = read.map_err(|_| wrong())?.intercept(&anywhere);
    let known = |proxy: &Intercept| matches!(proxy.uri().scheme_str(), Some("http" | "https"));
    proxy.filter(known).ok_or_else(wrong)
}

fn builder() -> Result<reqwest::ClientBuilder, String> {
    let proxies = Proxies::of_environment();
    builder_with(
        proxies,
        Duration::from_secs(10),
        Some(Duration::from_secs(60)),
    )
}

/// A client that waits this long to connect, and this long for more to arrive.
fn builder_with(
    proxies: Proxies,
    connect: Duration,
    read: Option<Duration>,
) -> Result<reqwest::ClientBuilder, String> {
    let tls = ClientConfig::clone(&*tls()?);
    let mut builder = reqwest::Client::builder();
    if let Some(read) = read {
        builder = builder.read_timeout(read);
    }
    Ok(proxies
        .set(builder)?
        .user_agent(format!("acp-gateway/{}", crate::version()))
        // An address may hold what signs in, which is not for where it leads.
        .referer(false)
        .connect_timeout(connect)
        .dns_resolver(std::sync::Arc::new(crate::names::Names))
        .tls_backend_preconfigured(tls))
}

/// An error with what caused it, which is where the reason is.
pub fn because(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(error) = cause {
        let reason = error.to_string();
        if !text.contains(&reason) {
            text = format!("{text}: {reason}");
        }
        cause = error.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
    use rustls::{ProtocolVersion, ServerConfig, SupportedProtocolVersion};
    use tokio_rustls::{TlsAcceptor, TlsConnector};

    use super::*;

    type Issuer = CertifiedIssuer<'static, KeyPair>;

    /// Somebody who signs certificates. They all have the same name.
    fn issuer() -> Issuer {
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap()
    }

    /// Connects to `name`, which shows a certificate for `localhost` by `issuer`.
    async fn shake_hands(
        config: &Arc<ClientConfig>,
        issuer: &Issuer,
        name: &'static str,
        version: &'static SupportedProtocolVersion,
    ) -> Result<ProtocolVersion, String> {
        let key = KeyPair::generate().unwrap();
        let shown = CertificateParams::new(["localhost".to_owned()]).unwrap();
        let shown = shown.signed_by(&key, issuer).unwrap().der().clone();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let server = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[version])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![shown], key.into())
            .unwrap();
        let (here, there) = tokio::io::duplex(64 * 1024);
        let connector = TlsConnector::from(Arc::clone(config));
        let (client, _server) = tokio::join!(
            connector.connect(ServerName::try_from(name).unwrap(), here),
            TlsAcceptor::from(Arc::new(server)).accept(there),
        );
        let client = client.map_err(|error| error.to_string())?;
        Ok(client.get_ref().1.protocol_version().unwrap())
    }

    #[tokio::test]
    async fn this_machines_certificates_count_but_are_read_only_when_needed() {
        static MACHINES: OnceLock<Issuer> = OnceLock::new();
        static READ: AtomicUsize = AtomicUsize::new(0);
        let machines = || {
            READ.fetch_add(1, Ordering::Relaxed);
            vec![MACHINES.get_or_init(issuer).der().clone()]
        };
        let named = issuer();
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), named.pem()).unwrap();
        let config = tls_with(Some(file.path()), machines).unwrap();

        let (new, old) = (&rustls::version::TLS13, &rustls::version::TLS12);
        let met = shake_hands(&config, &named, "localhost", new).await;
        assert_eq!(met, Ok(ProtocolVersion::TLSv1_3));
        assert_eq!(READ.load(Ordering::Relaxed), 0);

        let company = MACHINES.get_or_init(issuer);
        for (version, spoken) in [
            (new, ProtocolVersion::TLSv1_3),
            (old, ProtocolVersion::TLSv1_2),
        ] {
            let met = shake_hands(&config, company, "localhost", version).await;
            assert_eq!(met, Ok(spoken));
        }
        // Nobody else is trusted, nor somebody known under another name.
        let met = shake_hands(&config, &issuer(), "localhost", new).await;
        assert!(met.unwrap_err().contains("invalid peer certificate"));
        for known in [&named, company] {
            let met = shake_hands(&config, known, "elsewhere", new).await;
            assert!(met.unwrap_err().contains("not valid for name"));
        }
        assert_eq!(READ.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn this_machines_certificates_can_be_read() {
        // There may be none, as on a small server.
        let _some = machines();
    }

    fn proxies(variables: &[(&str, &str)]) -> Proxies {
        let on = [("NODE_USE_ENV_PROXY", "1")];
        let all = [&on, variables].concat();
        let value = |name: &str| Some(all.iter().find(|(known, _)| *known == name)?.1.to_owned());
        Proxies::of(value)
    }

    #[test]
    fn proxies_are_chosen_as_node_does() {
        let to = |variables: &[(&str, &str)], secure| {
            let proxy = proxies(variables).proxy(secure, "h.example", 443);
            proxy.map(|proxy| proxy.map(|proxy| proxy.uri().host().unwrap().to_owned()))
        };
        let named = |host: &str| Ok(Some(host.to_owned()));
        let both = [("HTTP_PROXY", "http://a:1"), ("https_proxy", "http://b:1")];
        assert_eq!(
            (to(&both, false), to(&both, true)),
            (named("a"), named("b"))
        );
        assert_eq!(to(&both[..1], true), named("a"));
        assert_eq!(
            to(&[("http_proxy", "http://c:1"), both[0]], false),
            named("c")
        );
        for (direct, goes) in [
            (".example", false),
            ("x, h.example", false),
            ("x\th.example.", false),
            ("H.Example:443", false),
            ("h.example:80", true),
            ("*.example", false),
            ("*.h.example", true),
            ("*", false),
            ("* ", false),
            ("x,*", false),
            ("ample", true),
            ("[::1]:443 ::1", true),
        ] {
            let proxy = to(&[both[0], ("NO_PROXY", direct)], false);
            assert_eq!(proxy.unwrap().is_some(), goes, "{direct}");
        }
        for direct in ["::1", "[::1]", "[::1]:80"] {
            let local = proxies(&[both[0], ("NO_PROXY", direct)]);
            let proxy = local.proxy(false, "[::1]", 80);
            assert!(proxy.unwrap().is_none(), "{direct}");
        }
        assert_eq!(to(&[("HTTP_PROXY", "")], false), Ok(None));
        assert_eq!(to(&[("HTTP_PROXY", "https://a:1")], false), named("a"));
        for wrong in ["no proxy", "socks5://a:1"] {
            assert!(to(&[("HTTP_PROXY", wrong)], false).is_err(), "{wrong}");
        }
        let off = Proxies::of(|name| (name == "HTTP_PROXY").then(|| "http://a:1".into()));
        assert!(off.proxy(false, "h", 80).unwrap().is_none());
    }

    #[test]
    fn a_client_heeds_the_same_proxies() {
        let client = |variables: &[(&str, &str)]| {
            builder_with(proxies(variables), Duration::ZERO, None).map(|_| ())
        };
        assert_eq!(
            client(&[("HTTP_PROXY", "http://a:1"), ("NO_PROXY", "b")]),
            Ok(())
        );
        assert!(client(&[("HTTP_PROXY", "no proxy")]).is_err());
    }

    #[tokio::test]
    async fn a_client_says_who_it_is_to_the_proxy() {
        use tokio::io::AsyncReadExt as _;
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://me:secret@{}", proxy.local_addr().unwrap());
        let proxies = proxies(&[("HTTP_PROXY", &url)]);
        let builder = builder_with(
            proxies,
            Duration::from_secs(5),
            Some(Duration::from_secs(5)),
        );
        let client = builder.unwrap().build().unwrap();
        let asked = async {
            let (mut stream, _) = proxy.accept().await.unwrap();
            let mut asked = vec![0; 4096];
            let length = stream.read(&mut asked).await.unwrap();
            String::from_utf8_lossy(&asked[..length]).to_lowercase()
        };
        let asks = client.get("http://agentrq.invalid/api").send();
        let (_, asked) = tokio::join!(asks, asked);
        assert!(
            asked.starts_with("get http://agentrq.invalid/api "),
            "{asked}"
        );
        assert!(
            asked.contains("proxy-authorization: basic bwu6c2vjcmv0"),
            "{asked}"
        );
    }

    #[test]
    fn a_client_can_be_made() {
        assert!(client().is_ok());
        assert!(tls_with(Some("/gone".as_ref()), Vec::new).is_ok());
    }

    #[test]
    fn a_file_without_certificates_adds_none() {
        assert_eq!(extra_certificates("/gone".as_ref()), []);
        assert_eq!(extra_certificates("Cargo.toml".as_ref()), []);
    }

    #[tokio::test]
    async fn a_server_that_does_not_answer_is_given_up_on() {
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", silent.local_addr().unwrap());
        let builder = builder_with(
            Proxies::default(),
            Duration::from_secs(5),
            Some(Duration::from_millis(50)),
        );
        let client = built(builder.unwrap()).unwrap();
        let answer = tokio::time::timeout(Duration::from_secs(5), client.get(url).send());
        assert!(answer.await.unwrap().unwrap_err().is_timeout());
    }

    #[tokio::test]
    async fn it_says_which_program_asks() {
        let (url, request) = crate::registry::tests::serve_and_tell("200 OK", "");
        client().unwrap().get(url).send().await.unwrap();
        let agent = format!("user-agent: acp-gateway/{}", crate::version());
        assert!(request.join().unwrap().to_lowercase().contains(&agent));
    }

    #[tokio::test]
    async fn an_error_says_what_caused_it() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        drop(listener);
        let error = client().unwrap().get(url).send().await.unwrap_err();
        let text = because(&error);
        assert!(text.to_lowercase().contains("refused"), "{text}");
    }
}
