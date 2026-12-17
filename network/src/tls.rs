use std::net::SocketAddr;
use std::sync::Arc;

use rustls::{ClientConfig, ServerConfig};
use rustls_pki_types::ServerName;
use tokio::net::TcpStream;
use tokio_rustls::{TlsAcceptor, TlsConnector, client, server};

use crate::connection::Connection;
use crate::error::NetworkError;

/// El nombre de servidor TLS es irrelevante para la verificación: TOFU se
/// basa en el fingerprint del certificado, no en el hostname. rustls exige
/// un `ServerName` igualmente, así que se usa siempre el mismo valor fijo.
const TLS_SERVER_NAME: &str = "ionconnect.local";

/// Plazo máximo para establecer la conexión TCP (no incluye el handshake TLS).
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Conecta por TCP a `addr` y sube la conexión a TLS 1.3 como cliente.
///
/// # Errors
///
/// Devuelve [`NetworkError::Io`] si falla la conexión TCP o el handshake TLS
/// (incluyendo el rechazo por fingerprint no confiable, ver `crypto`).
///
/// # Panics
///
/// Nunca debería entrar en pánico: `TLS_SERVER_NAME` es una constante fija y
/// válida como nombre DNS.
pub async fn connect_tls(
    addr: SocketAddr,
    client_config: Arc<ClientConfig>,
) -> Result<Connection<client::TlsStream<TcpStream>>, NetworkError> {
    // Sin plazo propio, un servidor que no contesta (Wi-Fi caído, equipo
    // apagado) dejaba el `connect` esperando los ~2 minutos del timeout del
    // kernel (`Connection timed out`) antes de que el backoff reintentara.
    let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
        .await
        .map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::TimedOut, "tiempo de conexión agotado")
        })??;
    tcp.set_nodelay(true)?;
    limit_unsent_bytes(&tcp);
    let server_name = ServerName::try_from(TLS_SERVER_NAME)
        .expect("\"ionconnect.local\" es un nombre DNS válido");
    let tls = TlsConnector::from(client_config)
        .connect(server_name, tcp)
        .await?;
    Ok(Connection::new(tls))
}

/// Acepta una conexión TCP ya establecida y la sube a TLS 1.3 como servidor.
///
/// # Errors
///
/// Devuelve [`NetworkError::Io`] si falla el handshake TLS (incluyendo el
/// rechazo por fingerprint de cliente no confiable, ver `crypto`).
pub async fn accept_tls(
    tcp: TcpStream,
    server_config: Arc<ServerConfig>,
) -> Result<Connection<server::TlsStream<TcpStream>>, NetworkError> {
    tcp.set_nodelay(true)?;
    limit_unsent_bytes(&tcp);
    let tls = TlsAcceptor::from(server_config).accept(tcp).await?;
    Ok(Connection::new(tls))
}

/// Tope de bytes escritos pero todavía no enviados que el kernel acepta en
/// el socket: un trozo de archivo (`CHUNK_SIZE`).
#[cfg(target_os = "linux")]
const MAX_UNSENT_BYTES: libc::c_int = 128 * 1024;

/// Las teclas y los trozos de archivo comparten esta conexión. Sin tope, el
/// kernel acepta varios MB en el buffer de envío (autotuning), y una tecla
/// escrita detrás de ellos espera a que salgan todos — cientos de ms en
/// Wi-Fi — por más que la aplicación la haya priorizado. Con
/// `TCP_NOTSENT_LOWAT` el socket deja de aceptar datos con ~un trozo
/// pendiente, así la cola queda en la aplicación, donde las teclas sí se
/// adelantan (ver `core::routing`). Si el kernel no lo soporta, se sigue
/// sin él: es una mejora de latencia, no un requisito.
#[cfg(target_os = "linux")]
fn limit_unsent_bytes(tcp: &TcpStream) {
    use std::os::fd::AsRawFd;
    let value = MAX_UNSENT_BYTES;
    // SAFETY: el fd es válido mientras `tcp` vive, y `value` es un `c_int`
    // con el largo que se declara — exactamente lo que pide `setsockopt`.
    let rc = unsafe {
        libc::setsockopt(
            tcp.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_NOTSENT_LOWAT,
            std::ptr::from_ref(&value).cast(),
            libc::socklen_t::try_from(std::mem::size_of::<libc::c_int>())
                .expect("size_of::<c_int>() entra en socklen_t"),
        )
    };
    if rc != 0 {
        tracing::debug!(
            err = %std::io::Error::last_os_error(),
            "no se pudo limitar los bytes sin enviar del socket"
        );
    }
}

#[cfg(not(target_os = "linux"))]
fn limit_unsent_bytes(_tcp: &TcpStream) {}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ionconnect_crypto::{
        Identity, InMemoryTrustStore, PairingMode, TrustStore, client_config, server_config,
    };
    use ionconnect_protocol::{Message, MouseMove};
    use tokio::net::TcpListener;

    use super::*;

    /// Socket real: el kernel tiene que aceptar la opción y devolver el
    /// mismo tope al consultarla.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn limit_unsent_bytes_sets_tcp_notsent_lowat() {
        use std::os::fd::AsRawFd;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("no se pudo abrir el listener");
        let tcp = TcpStream::connect(listener.local_addr().expect("dirección local"))
            .await
            .expect("conexión loopback");
        limit_unsent_bytes(&tcp);

        let mut value: libc::c_int = 0;
        let mut len = libc::socklen_t::try_from(std::mem::size_of::<libc::c_int>())
            .expect("entra en socklen_t");
        // SAFETY: fd válido y `value`/`len` del tamaño declarado.
        let rc = unsafe {
            libc::getsockopt(
                tcp.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_NOTSENT_LOWAT,
                std::ptr::from_mut(&mut value).cast(),
                &raw mut len,
            )
        };
        assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
        assert_eq!(value, MAX_UNSENT_BYTES);
    }

    #[tokio::test]
    async fn sends_a_message_over_a_real_mutual_tls_loopback_connection() {
        let client_identity = Identity::generate().expect("la generación no debería fallar");
        let server_identity = Identity::generate().expect("la generación no debería fallar");

        let client_trust = Arc::new(InMemoryTrustStore::new());
        client_trust.trust(server_identity.fingerprint());
        let server_trust = Arc::new(InMemoryTrustStore::new());
        server_trust.trust(client_identity.fingerprint());

        let client_cfg = client_config(&client_identity, client_trust, PairingMode::RejectUnknown)
            .expect("configuración de cliente válida");
        let server_cfg = server_config(&server_identity, server_trust, PairingMode::RejectUnknown)
            .expect("configuración de servidor válida");

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("no se pudo abrir el listener");
        let addr = listener.local_addr().expect("dirección local esperada");

        let server_task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept debería funcionar");
            let mut conn = accept_tls(tcp, server_cfg)
                .await
                .expect("el handshake TLS del servidor debería completarse");
            conn.recv()
                .await
                .expect("recv no debería fallar")
                .expect("se esperaba un mensaje")
        });

        let mut client_conn = connect_tls(addr, client_cfg)
            .await
            .expect("el handshake TLS del cliente debería completarse");
        client_conn
            .send(Message::MouseMove(MouseMove { x: 3, y: 4 }))
            .await
            .expect("send no debería fallar");

        let received = server_task
            .await
            .expect("el servidor no debería entrar en panic");
        assert_eq!(received, Message::MouseMove(MouseMove { x: 3, y: 4 }));
    }
}
