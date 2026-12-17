use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ionconnect_clipboard::{ArboardProvider, ClipboardChange, ClipboardWatcher, FilesChange};
use ionconnect_config::Settings;
use ionconnect_input::{CapturedEvent, InputInjector};
use ionconnect_network::{
    Backoff, Discovery, BackoffPolicy, Connection, UdpKey, connect_tls, is_newer, open_mouse_move,
};
use ionconnect_protocol::{
    Authentication, ClipboardFilesOffer, ClipboardMime, ClipboardSync, DisplayGeometry,
    FileBatchKind, Message, MouseButton, UdpHello,
};
use ionconnect_shared::{DeviceId, KeyModifiers};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::{mpsc, watch};
use tokio_rustls::client::TlsStream;
use tracing::{debug, info, trace, warn};

use crate::error::CoreError;
use crate::file_transfer::{FileSink, send_paths, serve_ipc_file_sends};
use crate::identity::local_device_id;
use crate::udp_peers::UDP_KEY_LABEL;

type ClientConnection = Connection<TlsStream<TcpStream>>;

/// Corre este equipo como cliente: recibe entrada de un `Server` y la
/// inyecta localmente. Se reconecta indefinidamente con backoff
/// exponencial — pensado para correr como servicio de fondo de larga
/// duración, no para una sola sesión.
///
/// # Errors
///
/// Devuelve [`CoreError`] si la configuración de identidad/criptografía
/// falla al inicio (errores de conexión individuales se reintentan
/// internamente, no se propagan).
pub async fn run_client(
    settings: Settings,
    config_dir: &Path,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<(), CoreError> {
    let identity = crate::identity::load_or_generate_identity(config_dir)?;
    let local_device = local_device_id(&identity);
    info!(device_id = %local_device, "identidad local cargada");

    let trust_store = Arc::new(crate::trust_store::FileTrustStore::load(
        config_dir.join("trusted_fingerprints"),
    )?);
    let pairing_mode = crate::server::to_crypto_pairing_mode(settings.pairing_mode);
    let client_config = ionconnect_crypto::client_config(&identity, trust_store, pairing_mode)?;

    // Sin `server_address` (o con el descubrimiento activo) el servidor se
    // busca por mDNS en cada intento de conexión, así que si el servidor
    // cambia de IP o de equipo el cliente lo encuentra solo.
    let discovery = if settings.server_address.is_none() && settings.discovery_enabled {
        Some(Discovery::new()?)
    } else {
        None
    };
    if settings.server_address.is_none() && discovery.is_none() {
        return Err(CoreError::Other(
            "sin server_address y con el descubrimiento desactivado no hay a dónde conectar"
                .to_string(),
        ));
    }

    // El inyector se construye **una sola vez** y se reutiliza en cada
    // reconexión. Antes se reconstruía por sesión, y en Wayland eso implica
    // negociar una sesión nueva del portal `RemoteDesktop` en cada hipo de
    // red o reinicio del servidor — GNOME muestra el diálogo de permiso cada
    // vez. Reutilizarlo (junto al `restore_token` persistido, ver
    // `WaylandPortalInjector::connect`) hace que el permiso se pida como
    // mucho una vez.
    let mut injector = create_injector(config_dir).await?;

    // Canal IPC local: la GUI le pide a este proceso que mande archivos al
    // servidor. `outgoing_rx` lo consume el bucle de sesión activo; si no hay
    // sesión, los mensajes esperan en el buffer acotado hasta la próxima.
    let (outgoing_tx, mut outgoing_rx) = mpsc::channel::<Message>(16);
    tokio::spawn(serve_ipc_file_sends(
        config_dir.join("ipc.token"),
        FileSink::Channel(outgoing_tx.clone()),
    ));
    // Crea `<Escritorio>/ionconnect` ya, para que el usuario la vea.
    tokio::spawn(crate::file_transfer::ensure_transfer_dir());

    let mut backoff = Backoff::new(BackoffPolicy::default());
    loop {
        let outcome = tokio::select! {
            outcome = async {
                let addresses = resolve_server_addresses(&settings, discovery.as_ref()).await?;
                let mut last_err = None;
                for address in addresses {
                    match run_single_session(
                        &settings,
                        client_config.clone(),
                        local_device,
                        address,
                        &mut injector,
                        &outgoing_tx,
                        &mut outgoing_rx,
                    )
                    .await
                    {
                        Ok(()) => return Ok(()),
                        Err(err) => {
                            debug!(%address, %err, "falló este candidato, probando el siguiente");
                            last_err = Some(err);
                        }
                    }
                }
                Err(last_err.unwrap_or_else(|| CoreError::Other("sin direcciones".to_string())))
            } => outcome,
            // La GUI cerró su ventana (SIGTERM): terminar sin reintentar. La
            // sesión en curso se cancela al salir del `select!`; el servidor
            // detecta la caída del TCP y recupera el control local.
            _ = shutdown.changed() => {
                info!("apagado solicitado, cerrando el cliente");
                return Ok(());
            }
        };
        match outcome {
            // Desconexión limpia (el servidor cerró o mandó `Disconnect`):
            // no se reintenta, el cliente termina.
            Ok(()) => return Ok(()),
            Err(err) => {
                let delay = backoff.next_delay();
                warn!(%err, delay_ms = delay.as_millis(), "reintentando conexión");
                tokio::select! {
                    () = tokio::time::sleep(delay) => {}
                    _ = shutdown.changed() => {
                        info!("apagado solicitado durante el backoff, cerrando el cliente");
                        return Ok(());
                    }
                }
            }
        }
    }
}

/// Cuánto espera cada ronda de descubrimiento antes de darse por vencida
/// (el backoff del bucle principal decide cuándo reintentar).
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);

/// Candidatos a servidor para este intento: `server_address` si está
/// configurada (acepta `host:puerto`, no solo IP literal), o los servidores
/// `IonConnect` que respondan por mDNS. Si el emparejamiento es estricto, los
/// equipos ya conocidos (`peers`) van primero.
async fn resolve_server_addresses(
    settings: &Settings,
    discovery: Option<&Discovery>,
) -> Result<Vec<SocketAddr>, CoreError> {
    if let Some(manual) = settings.server_address.as_deref() {
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host(manual)
            .await
            .map_err(|e| CoreError::Other(format!("server_address inválida: {e}")))?
            .collect();
        return if addrs.is_empty() {
            Err(CoreError::Other(format!("server_address sin resolver: {manual}")))
        } else {
            Ok(addrs)
        };
    }
    let discovery = discovery.ok_or_else(|| CoreError::Other("descubrimiento inactivo".into()))?;
    let receiver = discovery.browse()?;
    let found = tokio::task::spawn_blocking(move || {
        let deadline = std::time::Instant::now() + DISCOVERY_TIMEOUT;
        let mut peers = Vec::new();
        while let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) {
            match receiver.recv_timeout(left) {
                Ok(event) => {
                    if let Some(peer) = ionconnect_network::peer_from_event(&event) {
                        let known = !peers.is_empty();
                        peers.push(peer);
                        // Con el primero resuelto alcanza; un pequeño margen
                        // permite que lleguen sus otras direcciones.
                        if !known {
                            std::thread::sleep(Duration::from_millis(300));
                        }
                    }
                }
                Err(_) => break,
            }
            if !peers.is_empty() {
                // Vacía lo que ya esté listo sin bloquear más.
                while let Ok(event) = receiver.try_recv() {
                    if let Some(peer) = ionconnect_network::peer_from_event(&event) {
                        peers.push(peer);
                    }
                }
                break;
            }
        }
        peers
    })
    .await
    .map_err(|e| CoreError::Other(e.to_string()))?;
    let _ = discovery.stop_browse();

    let mut peers = found;
    // Peers configurados (device_id conocido) primero.
    peers.sort_by_key(|p| {
        !p.device_id
            .as_deref()
            .is_some_and(|id| settings.peers.iter().any(|c| c.device_id == id))
    });
    let addrs: Vec<SocketAddr> = peers
        .iter()
        .flat_map(ionconnect_network::DiscoveredPeer::socket_addrs).collect();
    if addrs.is_empty() {
        return Err(CoreError::Other(
            "no se encontró ningún servidor IonConnect en la red local".to_string(),
        ));
    }
    info!(candidates = addrs.len(), "servidor(es) descubierto(s) por mDNS");
    Ok(addrs)
}

async fn run_single_session(
    settings: &Settings,
    client_config: Arc<rustls::ClientConfig>,
    local_device: DeviceId,
    address: SocketAddr,
    injector: &mut ClientInjector,
    outgoing_tx: &mpsc::Sender<Message>,
    outgoing_rx: &mut mpsc::Receiver<Message>,
) -> Result<(), CoreError> {
    let mut conn = connect_tls(address, client_config).await?;

    conn.send(Message::Authentication(Authentication {
        device_id: local_device,
        device_name: settings.device_name.clone(),
        protocol_version: 1,
        cert_fingerprint: [0u8; 32],
    }))
    .await?;
    let Some(Message::Authentication(server_auth)) = conn.recv().await? else {
        return Err(CoreError::Other(
            "el servidor no respondió con Authentication".to_string(),
        ));
    };
    info!(server = %server_auth.device_name, "conectado al servidor");

    if let Some(geometry) = local_display_geometry() {
        info!(
            width = geometry.width,
            height = geometry.height,
            "reportando resolución real al servidor"
        );
        conn.send(Message::DisplayGeometry(geometry)).await?;
    } else {
        warn!(
            "no se pudo detectar la resolución real de este equipo — el servidor va a asumir la suya propia"
        );
    }

    // Socket efímero para recibir los `MouseMove` continuos por UDP (ver
    // `core::udp_peers`) — se deriva una clave nueva por sesión a partir de
    // la conexión TLS ya autenticada, y se le avisa al servidor a qué
    // puerto mandar. Se re-arma en cada reconexión a propósito: `seq`
    // arranca de 0 de los dos lados, así que mezclarlo con el estado de una
    // sesión anterior rompería la comprobación de frescura.
    let udp_socket = UdpSocket::bind(("0.0.0.0", 0)).await?;
    let udp_port = udp_socket.local_addr()?.port();
    let udp_key = {
        let mut key_bytes = [0u8; 32];
        conn.get_ref()
            .get_ref()
            .1
            .export_keying_material(&mut key_bytes, UDP_KEY_LABEL, None)
            .map_err(|e| CoreError::Other(format!("no se pudo derivar la clave UDP: {e}")))?;
        UdpKey::new(&key_bytes)?
    };
    conn.send(Message::UdpHello(UdpHello { port: udp_port }))
        .await?;
    info!(port = udp_port, "puerto UDP anunciado al servidor");

    // Sin portapapeles (servicio sin `DISPLAY`/`XAUTHORITY`, servidor X
    // inalcanzable) la sesión sigue funcionando: antes este error cortaba la
    // conexión recién establecida y el backoff la reintentaba en bucle, con
    // el mouse trabado entre intentos.
    let clipboard = match ArboardProvider::new() {
        Ok(provider) => Some(Arc::new(AsyncMutex::new(ClipboardWatcher::new(provider)))),
        Err(err) => {
            warn!(%err, "portapapeles no disponible — se sigue sin sincronizarlo");
            None
        }
    };

    session_loop(
        &mut conn,
        injector,
        clipboard.as_ref(),
        &udp_socket,
        &udp_key,
        outgoing_tx,
        outgoing_rx,
    )
    .await
}

/// Resolución real del escritorio virtual de este equipo, para que el
/// servidor calcule bien dónde reaparece el cursor en vez de asumir que
/// el cliente tiene la misma resolución que él (ver
/// `ionconnect_screen`/`crate::handoff::HandoffState::clamp_to_active_desktop`
/// para el porqué importa). `None` si no se pudo detectar — el servidor
/// sigue funcionando igual que antes de que existiera este mensaje.
fn local_display_geometry() -> Option<DisplayGeometry> {
    #[cfg(windows)]
    {
        let (_, _, width, height) = ionconnect_input::win32::virtual_screen_geometry();
        if width <= 0 || height <= 0 {
            return None;
        }
        #[allow(clippy::cast_sign_loss)]
        return Some(DisplayGeometry {
            width: width as u32,
            height: height as u32,
        });
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        // El portal `RemoteDesktop` que usa el cliente Wayland no expone
        // todavía una forma barata de consultar la geometría real (a
        // diferencia del portal `InputCapture` del lado servidor, que sí
        // tiene `zones()`), pero casi toda sesión Wayland tiene un
        // `XWayland` detrás — el mismo que usa `create_injector` para
        // XTEST — así que se intenta igual por ahí en vez de rendirse de
        // entrada solo por ver `XDG_SESSION_TYPE=wayland`. Si no hay
        // XWayland (o no hay ningún X11 disponible), `root_geometry`
        // simplemente falla y se cae a `None`, igual que antes.
        return ionconnect_input::x11::X11Control::root_geometry()
            .ok()
            .map(|(width, height)| DisplayGeometry { width, height });
    }
    #[allow(unreachable_code)]
    None
}

/// Inyector ya elegido para esta sesión.
///
/// El backend del portal de Wayland vive en su propia variante en vez de
/// detrás del `dyn InputInjector` sincrónico a propósito: su implementación
/// sincrónica tiene que bloquear un hilo del runtime (`block_in_place`) en
/// **cada** evento para poder esperar la llamada D-Bus. A cientos de eventos
/// por segundo eso no solo cuesta el traspaso de hilo — impide que el bucle
/// de sesión vacíe el socket UDP mientras tanto, así que los movimientos se
/// acumulan y después se reproducen en ráfaga: se percibe como cortes y
/// arrastre. Esperando la llamada de forma async no se bloquea ningún hilo y
/// el bucle sigue atendiendo el resto.
enum ClientInjector {
    /// Backends nativamente sincrónicos y baratos (X11 vía XTEST, Windows
    /// vía `SendInput`): inyectar es una llamada local, no un round trip.
    Sync(Box<dyn InputInjector>),
    #[cfg(all(unix, not(target_os = "macos")))]
    WaylandPortal(Box<ionconnect_input::wayland::WaylandPortalInjector>),
}

impl ClientInjector {
    /// Un fallo puntual de inyección no corta la sesión: se descarta ese
    /// evento (mismo criterio que antes de existir este enum).
    async fn inject(&mut self, event: &CapturedEvent) {
        let result = match self {
            Self::Sync(injector) => injector.inject(event),
            #[cfg(all(unix, not(target_os = "macos")))]
            Self::WaylandPortal(injector) => injector.inject_async(event).await,
        };
        if let Err(err) = result {
            debug!(%err, "no se pudo inyectar un evento");
        }
    }
}

/// Teclas y botones que este equipo inyectó como presionados y todavía no
/// vio su liberación correspondiente. Si la sesión termina (conexión
/// cortada, servidor que se cayó con el control activo, error de red) a
/// mitad de una tecla u botón mantenido, sin esto se queda "pegado" a
/// nivel de sistema operativo — p. ej. un modificador atascado hace que
/// todo lo que se escriba después parezca no responder. `session_loop`
/// garantiza [`Self::release_all`] al salir, pase lo que pase.
#[derive(Default)]
struct HeldInput {
    keys: HashSet<u32>,
    buttons: HashSet<MouseButton>,
}

impl HeldInput {
    fn track(&mut self, event: &CapturedEvent) {
        match *event {
            CapturedEvent::Key {
                keycode,
                pressed: true,
                ..
            } => {
                self.keys.insert(keycode);
            }
            CapturedEvent::Key {
                keycode,
                pressed: false,
                ..
            } => {
                self.keys.remove(&keycode);
            }
            CapturedEvent::MouseButton {
                button,
                pressed: true,
            } => {
                self.buttons.insert(button);
            }
            CapturedEvent::MouseButton {
                button,
                pressed: false,
            } => {
                self.buttons.remove(&button);
            }
            CapturedEvent::MouseMove { .. } | CapturedEvent::AbsolutePosition { .. } => {}
        }
    }

    async fn release_all(&mut self, injector: &mut ClientInjector) {
        for keycode in self.keys.drain() {
            warn!(keycode, "liberando tecla que quedó pegada al cortarse la sesión");
            injector
                .inject(&CapturedEvent::Key {
                    keycode,
                    modifiers: KeyModifiers::NONE,
                    pressed: false,
                })
                .await;
        }
        for button in self.buttons.drain() {
            warn!(?button, "liberando botón que quedó pegado al cortarse la sesión");
            injector
                .inject(&CapturedEvent::MouseButton {
                    button,
                    pressed: false,
                })
                .await;
        }
    }
}

/// Cada cuánto se le pregunta al sistema si cambió el portapapeles local.
const CLIPBOARD_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Sondea el portapapeles local y entrega por `sink` cada cambio genuino.
///
/// Corre en su propia tarea, y cada lectura va a un hilo bloqueante: leer el
/// portapapeles es una llamada síncrona que habla con el servidor
/// X/compositor y puede tardar cientos de milisegundos cuando la aplicación
/// que lo posee está ocupada (justo el caso de "muchas cosas abiertas").
/// Antes esto vivía dentro del mismo `select!` que la recepción de red, así
/// que cada una de esas lecturas lentas congelaba también la inyección de
/// mouse y teclado. Ahora el bucle de sesión solo recibe el resultado ya
/// listo por un canal, y `Connection` sigue teniendo un único dueño.
async fn poll_clipboard_changes(
    clipboard: Arc<AsyncMutex<ClipboardWatcher<ArboardProvider>>>,
    sink: mpsc::Sender<ClipboardChange>,
) {
    let mut ticker = tokio::time::interval(CLIPBOARD_POLL_INTERVAL);
    // Un fallo persistente se repetiría dos veces por segundo: se avisa solo
    // al empezar a fallar.
    let mut failing = false;
    loop {
        ticker.tick().await;
        let clipboard = clipboard.clone();
        let polled =
            tokio::task::spawn_blocking(move || clipboard.blocking_lock().poll_all()).await;
        match polled {
            Ok(Ok(change)) => {
                failing = false;
                if !change.is_empty() && sink.send(change).await.is_err() {
                    break;
                }
            }
            Ok(Err(err)) => {
                if !failing {
                    warn!(%err, "error leyendo el portapapeles");
                    failing = true;
                }
            }
            Err(err) => {
                warn!(%err, "la tarea de lectura del portapapeles terminó mal");
                break;
            }
        }
    }
}

/// Sea cual sea el motivo de salida (desconexión limpia o error de red vía
/// `?`), la tarea de inyección libera cualquier tecla/botón que haya quedado
/// a medio presionar — ver [`HeldInput`] — y se detiene el sondeo del
/// portapapeles de esta sesión.
async fn session_loop(
    conn: &mut ClientConnection,
    injector: &mut ClientInjector,
    clipboard: Option<&Arc<AsyncMutex<ClipboardWatcher<ArboardProvider>>>>,
    udp_socket: &UdpSocket,
    udp_key: &UdpKey,
    outgoing_tx: &mpsc::Sender<Message>,
    outgoing_rx: &mut mpsc::Receiver<Message>,
) -> Result<(), CoreError> {
    // Sin portapapeles `clipboard_tx` se descarta enseguida: el canal queda
    // cerrado y su rama del `select!` deja de dispararse.
    let (clipboard_tx, clipboard_rx) = mpsc::channel(4);
    let poller = clipboard.map(|c| tokio::spawn(poll_clipboard_changes(c.clone(), clipboard_tx)));

    // Transferencias entrantes desde el servidor — se escriben a
    // `<Escritorio>/ionconnect/`. Vive por sesión; los `.part` a medias se
    // descartan al terminar.
    let mut incoming_files =
        crate::file_transfer::IncomingFiles::new(crate::file_transfer::default_transfer_dir());

    // La inyección corre como un futuro concurrente al bucle de red, no como
    // una rama del mismo `select!` (ver `injection_task` para el porqué):
    // así, mientras una inyección espera su round trip D-Bus, el `select!`
    // de abajo sigue puliendo el bucle de red. No se usa `tokio::spawn`
    // para poder prestar `&mut injector` y reutilizarlo entre reconexiones
    // sin devolverlo por valor. El movimiento va por un `watch` — coalesce
    // solo, únicamente sobrevive la posición más fresca — y lo discreto
    // (teclas, clicks) por una cola acotada que preserva el orden.
    let (moves_tx, moves_rx) = watch::channel(None);
    let (discrete_tx, discrete_rx) = mpsc::channel(128);

    let injection = injection_task(injector, moves_rx, discrete_rx, outgoing_tx.clone());
    tokio::pin!(injection);

    let result = {
        let net = session_loop_inner(
            conn,
            &moves_tx,
            &discrete_tx,
            clipboard,
            udp_socket,
            udp_key,
            clipboard_rx,
            outgoing_tx,
            outgoing_rx,
            &mut incoming_files,
        );
        tokio::pin!(net);
        tokio::select! {
            r = &mut net => r,
            () = &mut injection => {
                // `injection_task` solo termina al cerrarse los canales, y
                // eso todavía no pasó — si llega acá es un bug interno.
                warn!("la tarea de inyección terminó antes que el bucle de sesión");
                Ok(())
            }
        }
    };

    // Cada reconexión arranca su propio sondeo: sin esto se acumularía uno
    // por sesión, todos leyendo el mismo portapapeles.
    if let Some(poller) = poller {
        poller.abort();
    }
    // Cerrar los dos canales le avisa a la inyección que la sesión terminó:
    // drena lo discreto pendiente, libera lo que quedó presionado
    // (`HeldInput::release_all`) y recién ahí termina — por eso se la espera
    // antes de devolver el control al bucle de reconexión.
    drop(moves_tx);
    drop(discrete_tx);
    injection.await;
    incoming_files.abort_all().await;
    result
}

/// Inyecta lo que llega por los canales, fuera del bucle de red.
///
/// El porqué de la tarea aparte: en el backend Wayland cada inyección es un
/// round trip D-Bus al portal (milisegundos), y cuando eso se esperaba
/// dentro del mismo `select!` que recibía la red, todo lo demás quedaba
/// detrás — el teclado se sentía trabado porque cada tecla hacía cola detrás
/// de una racha de movimientos, y cada movimiento pagaba su round trip
/// entero antes de mirar el siguiente. Acá el bucle de red nunca espera una
/// inyección: publica y sigue leyendo.
///
/// El orden se cuida en dos frentes:
/// - `biased` hacia la cola discreta: una tecla o click se inyecta apenas
///   llega, sin esperar a que se drene el movimiento (que coalesce solo en
///   el `watch`, así que nunca hay "racha" acumulada que drenar).
/// - Antes de cada evento discreto se aplica la posición más fresca aún no
///   inyectada: un click debe caer donde el cursor está *ahora*, no donde
///   estaba en la última inyección de movimiento.
async fn injection_task(
    injector: &mut ClientInjector,
    mut moves: watch::Receiver<Option<(i32, i32)>>,
    mut discrete: mpsc::Receiver<Discrete>,
    outgoing: mpsc::Sender<Message>,
) {
    let mut held = HeldInput::default();
    // Deduplicación por valor en vez de por la marca "visto" del `watch`:
    // `has_changed()` devuelve `Err` apenas el emisor se cierra aunque quede
    // un valor sin ver, y la marca tampoco distingue "cambió a lo mismo".
    // Como `MouseMove` es posición absoluta, comparar contra la última
    // inyectada es exacto y no depende del estado del canal.
    let mut last_injected: Option<(i32, i32)> = None;
    loop {
        tokio::select! {
            biased;
            event = discrete.recv() => {
                let Some(event) = event else { break };
                // Posición fresca primero — ver el comentario del doc.
                let position = *moves.borrow_and_update();
                inject_move_if_new(injector, position, &mut last_injected).await;
                match event {
                    Discrete::Input(event) => {
                        held.track(&event);
                        injector.inject(&event).await;
                    }
                    // Va por esta cola, y no directo desde el bucle de red,
                    // justamente por el orden: tiene que resolverse después
                    // de inyectar todo lo anterior y **antes** de la
                    // liberación del botón que viene detrás.
                    Discrete::DragQuery => send_dragged_files(&outgoing).await,
                }
            }
            changed = moves.changed() => {
                match changed {
                    Ok(()) => {
                        // `borrow` devuelve el más nuevo aunque haya vuelto
                        // a cambiar entre el aviso y esta lectura.
                        let position = *moves.borrow();
                        inject_move_if_new(injector, position, &mut last_injected).await;
                    }
                    // El emisor se cerró: la sesión terminó.
                    Err(_) => break,
                }
            }
        }
    }
    // Drenar los release que hayan quedado encolados antes de liberar a
    // ciegas: así `HeldInput` ve la liberación real y `release_all` no
    // manda un release duplicado.
    while let Ok(event) = discrete.try_recv() {
        if let Discrete::Input(event) = event {
            held.track(&event);
            injector.inject(&event).await;
        }
    }
    held.release_all(injector).await;
}

/// Lo que viaja por la cola ordenada hacia [`injection_task`].
#[derive(Debug, Clone, Copy)]
enum Discrete {
    /// Tecla o botón a inyectar.
    Input(CapturedEvent),
    /// El servidor avisó que el cursor sale de esta pantalla con el botón
    /// izquierdo apretado (`Message::DragQuery`).
    DragQuery,
}

/// Si el usuario estaba arrastrando archivos en este equipo, cancela ese
/// arrastre y se los manda al servidor, que los deja en su carpeta de
/// transferencias. Sin arrastre en curso no hace nada.
///
/// La consulta al sistema es síncrona (habla con el servidor X / con OLE) y
/// puede tardar unos cientos de milisegundos, así que va a un hilo
/// bloqueante; se la espera acá a propósito, porque lo que sigue en la cola
/// es la liberación del botón y no debe inyectarse antes de saber si había
/// que cancelar el arrastre.
async fn send_dragged_files(outgoing: &mpsc::Sender<Message>) {
    info!("el servidor pregunta si hay un arrastre de archivos en curso");
    let paths = tokio::task::spawn_blocking(take_dragged_files)
        .await
        .unwrap_or_default();
    if paths.is_empty() {
        // Sin esto el fallo es mudo. Bajo Wayland, el gestor de archivos
        // nativo (Nautilus, Dolphin…) no habla XDND: su arrastre no pasa por
        // el servidor X y no hay forma de verlo desde acá.
        if std::env::var("XDG_SESSION_TYPE").is_ok_and(|v| v == "wayland") {
            warn!(
                "no se detectó ningún arrastre de archivos. Esta sesión es Wayland: los \
                 arrastres entre apps Wayland nativas no se pueden ver — iniciá sesión en \
                 «Ubuntu en Xorg» o abrí el gestor de archivos con GDK_BACKEND=x11"
            );
        } else {
            info!("no se detectó ningún arrastre de archivos en este equipo");
        }
        return;
    }
    info!(count = paths.len(), "enviando archivos arrastrados al servidor");
    let outgoing = outgoing.clone();
    tokio::spawn(async move {
        send_paths(paths, Some(FileBatchKind::Downloads), &outgoing).await;
    });
}

/// Archivos que el usuario está arrastrando ahora mismo en este equipo, con
/// ese arrastre ya cancelado — o vacío si no hay ninguno.
fn take_dragged_files() -> Vec<std::path::PathBuf> {
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        return ionconnect_input::x11::take_dragged_files().paths;
    }
    #[cfg(windows)]
    {
        return ionconnect_input::win32::take_dragged_files();
    }
    #[allow(unreachable_code)]
    Vec::new()
}

/// Inyecta `position` solo si difiere de la última ya inyectada — ver el
/// comentario sobre `last_injected` en [`injection_task`].
async fn inject_move_if_new(
    injector: &mut ClientInjector,
    position: Option<(i32, i32)>,
    last_injected: &mut Option<(i32, i32)>,
) {
    if position.is_none() || position == *last_injected {
        return;
    }
    let Some((x, y)) = position else { return };
    *last_injected = position;
    injector.inject(&CapturedEvent::MouseMove { x, y }).await;
}

/// Descifra un datagrama y devuelve su posición solo si es más nueva que la
/// última aceptada, actualizando `last_seen`. Un datagrama viejo, repetido o
/// inválido se descarta sin cortar nada — es exactamente la tolerancia a
/// pérdida y reordenamiento que justifica usar UDP acá.
fn accept_mouse_move(
    udp_key: &UdpKey,
    datagram: &[u8],
    last_seen: &mut Option<u32>,
) -> Option<(i32, i32)> {
    match open_mouse_move(udp_key, datagram) {
        Ok((seq, x, y)) => {
            if last_seen.is_none_or(|last| is_newer(seq, last)) {
                *last_seen = Some(seq);
                Some((x, y))
            } else {
                None
            }
        }
        Err(err) => {
            warn!(%err, "datagrama UDP inválido, descartado");
            None
        }
    }
}

/// Manda un evento discreto (tecla, click) a la tarea de inyección. Si la
/// cola está llena espera — a tasa humana de tecleo nunca pasa; si pasa es
/// que el backend de inyección está colgado y frenar acá es lo correcto.
/// `Err` = la tarea de inyección murió: se corta la sesión para reconectar
/// con un inyector nuevo en vez de seguir descartando entrada en silencio.
async fn send_discrete(
    discrete_tx: &mpsc::Sender<Discrete>,
    event: CapturedEvent,
) -> Result<(), CoreError> {
    discrete_tx
        .send(Discrete::Input(event))
        .await
        .map_err(|_| CoreError::Other("la tarea de inyección terminó inesperadamente".to_string()))
}

#[allow(clippy::too_many_arguments)]
async fn session_loop_inner(
    conn: &mut ClientConnection,
    moves_tx: &watch::Sender<Option<(i32, i32)>>,
    discrete_tx: &mpsc::Sender<Discrete>,
    clipboard: Option<&Arc<AsyncMutex<ClipboardWatcher<ArboardProvider>>>>,
    udp_socket: &UdpSocket,
    udp_key: &UdpKey,
    mut clipboard_rx: mpsc::Receiver<ClipboardChange>,
    outgoing_tx: &mpsc::Sender<Message>,
    outgoing_rx: &mut mpsc::Receiver<Message>,
    incoming_files: &mut crate::file_transfer::IncomingFiles,
) -> Result<(), CoreError> {
    // Archivos que el usuario copió en este equipo y ya se le anunciaron al
    // servidor: `(set_id, rutas)`. El servidor los pide con ese `set_id`
    // cuando el cursor vuelve a su pantalla (ver `crate::clipboard_files`).
    let mut copied: Option<(u64, Vec<std::path::PathBuf>)> = None;
    let mut next_set_id = 1u64;
    // `None` = todavía no se aceptó ningún `MouseMove` por UDP en esta
    // sesión — el primero siempre se acepta, después se exige que la
    // secuencia sea más nueva (ver `ionconnect_network::is_newer`).
    let mut udp_last_seen: Option<u32> = None;
    let mut udp_buf = [0u8; 64];
    let remote_text = clipboard.map(|c| crate::server::spawn_remote_text_applier(c.clone()));
    loop {
        tokio::select! {
            incoming = conn.recv() => {
                match incoming? {
                    Some(Message::MouseMove(m)) => {
                        // Camino de respaldo TCP (antes del `UdpHello` del
                        // lado servidor) — mismo `watch` que el UDP: solo
                        // importa la posición más fresca.
                        let _ = moves_tx.send(Some((m.x, m.y)));
                    }
                    Some(Message::MouseClick(c)) => {
                        send_discrete(discrete_tx, CapturedEvent::MouseButton { button: c.button, pressed: c.pressed }).await?;
                    }
                    Some(Message::KeyboardPress(k)) => {
                        send_discrete(discrete_tx, CapturedEvent::Key { keycode: k.keycode, modifiers: k.modifiers, pressed: true }).await?;
                    }
                    Some(Message::KeyboardRelease(k)) => {
                        send_discrete(discrete_tx, CapturedEvent::Key { keycode: k.keycode, modifiers: k.modifiers, pressed: false }).await?;
                    }
                    Some(Message::ClipboardSync(sync)) => {
                        // Sin esperar: ver `server::spawn_remote_text_applier`.
                        if let (Some(remote_text), Ok(text)) = (&remote_text, String::from_utf8(sync.data)) {
                            remote_text.send_replace(Some(text));
                        }
                    }
                    Some(Message::FileOffer(offer)) => incoming_files.on_offer(offer).await,
                    Some(Message::FileChunk(chunk)) => incoming_files.on_chunk(chunk).await,
                    Some(Message::FileEnd(end)) => {
                        incoming_files.on_end(end).await;
                    }
                    Some(Message::FileAbort(abort)) => incoming_files.on_abort(abort).await,
                    Some(Message::FileBatchEnd(end)) => {
                        finish_batch(incoming_files, clipboard, end).await;
                    }
                    Some(Message::ClipboardFilesRequest(request)) => {
                        send_copied_files(copied.as_ref(), request.set_id, outgoing_tx);
                    }
                    Some(Message::DragQuery) => {
                        discrete_tx.send(Discrete::DragQuery).await.map_err(|_| {
                            CoreError::Other(
                                "la tarea de inyección terminó inesperadamente".to_string(),
                            )
                        })?;
                    }
                    Some(Message::Disconnect(_)) | None => return Ok(()),
                    _ => {}
                }
            }
            // Archivo que la GUI local pidió enviar al servidor (ver
            // `serve_ipc_file_sends`): sale por la misma conexión confiable.
            Some(message) = outgoing_rx.recv() => {
                conn.send(message).await?;
            }
            // Deltas continuos de MouseMove (ver `core::input_session` del
            // lado servidor) — pérdida/desorden es tolerable acá, por eso
            // van por UDP en vez de por `conn`. Un datagrama inválido o
            // viejo se descarta con un log, nunca corta la sesión (a
            // diferencia de `conn.recv()?` arriba, que si falla sí es
            // fatal para la conexión confiable).
            result = udp_socket.recv_from(&mut udp_buf) => {
                match result {
                    Ok((len, _from)) => {
                        let mut freshest = accept_mouse_move(
                            udp_key, &udp_buf[..len], &mut udp_last_seen,
                        );

                        // Vaciar de una lo que ya esté encolado en el socket y
                        // quedarse solo con la posición más nueva: `MouseMove`
                        // lleva posición absoluta, así que las intermedias no
                        // aportan nada y publicarlas una por una solo haría
                        // girar este bucle de más. El `watch` hacia la tarea
                        // de inyección coalesce igual, pero drenar acá evita
                        // despertar el `select!` una vez por datagrama viejo.
                        let mut dropped = 0u32;
                        while let Ok((len, _from)) = udp_socket.try_recv_from(&mut udp_buf) {
                            if let Some(newer) = accept_mouse_move(
                                udp_key, &udp_buf[..len], &mut udp_last_seen,
                            ) {
                                if freshest.is_some() {
                                    dropped += 1;
                                }
                                freshest = Some(newer);
                            }
                        }
                        // `trace`: pasa en casi cada movimiento del mouse,
                        // dentro del bucle que recibe teclas y clics.
                        if dropped > 0 {
                            trace!(dropped, "posiciones intermedias descartadas al vaciar el socket UDP");
                        }

                        if let Some((x, y)) = freshest {
                            let _ = moves_tx.send(Some((x, y)));
                        }
                    }
                    Err(err) => warn!(%err, "error leyendo el socket UDP de MouseMove"),
                }
            }
            // Cambio local del portapapeles ya detectado por la tarea de
            // sondeo (ver `poll_clipboard_changes`) — acá solo queda
            // mandarlo, que es barato.
            Some(change) = clipboard_rx.recv() => {
                if let Some(text) = change.text {
                    conn.send(Message::ClipboardSync(ClipboardSync {
                        mime: ClipboardMime::Text,
                        data: text.into_bytes(),
                    })).await?;
                }
                let offer = change
                    .files
                    .map(|files| offer_for(files, &mut copied, &mut next_set_id));
                if let Some(offer) = offer {
                    conn.send(Message::ClipboardFilesOffer(offer)).await?;
                }
            }
        }
    }
}

/// Terminó de llegar un lote de archivos del servidor. Si son archivos que
/// se copiaron allá (Ctrl+C), se publican en el portapapeles de este equipo
/// para poder pegarlos; los arrastrados ya quedaron en su carpeta.
async fn finish_batch(
    incoming_files: &mut crate::file_transfer::IncomingFiles,
    clipboard: Option<&Arc<AsyncMutex<ClipboardWatcher<ArboardProvider>>>>,
    end: ionconnect_protocol::FileBatchEnd,
) {
    if let Some(batch) = incoming_files.on_batch_end(end).await
        && batch.kind == FileBatchKind::Clipboard
    {
        if let Some(clipboard) = clipboard {
            crate::server::publish_received_files(clipboard, batch.paths).await;
        } else {
            warn!("archivos recibidos pero sin portapapeles para publicarlos — quedan en su carpeta");
        }
    }
}

/// El servidor pidió los archivos anunciados con `set_id`: si siguen siendo
/// los que el usuario tiene copiados, se los manda como lote de portapapeles.
/// Un pedido por un anuncio viejo (ya se copió otra cosa) se ignora.
fn send_copied_files(
    copied: Option<&(u64, Vec<std::path::PathBuf>)>,
    set_id: u64,
    outgoing: &mpsc::Sender<Message>,
) {
    let Some((_, paths)) = copied.filter(|(current, _)| *current == set_id) else {
        return;
    };
    info!(count = paths.len(), "enviando al servidor los archivos copiados acá");
    let (paths, outgoing) = (paths.clone(), outgoing.clone());
    // En una tarea aparte: el bucle de sesión es quien vacía el canal de
    // salida, no puede esperarse a sí mismo.
    tokio::spawn(async move {
        send_paths(paths, Some(FileBatchKind::Clipboard), &outgoing).await;
    });
}

/// Anota qué archivos tiene copiados el usuario en este equipo y arma el
/// aviso para el servidor. Solo metadatos: los bytes viajan cuando el
/// servidor los pide. `set_id == 0` retira el aviso anterior.
fn offer_for(
    files: FilesChange,
    copied: &mut Option<(u64, Vec<std::path::PathBuf>)>,
    next_set_id: &mut u64,
) -> ClipboardFilesOffer {
    match files {
        FilesChange::Copied(paths) => {
            info!(count = paths.len(), "archivos copiados en este equipo");
            let set_id = *next_set_id;
            *next_set_id += 1;
            let file_count = u32::try_from(paths.len()).unwrap_or(u32::MAX);
            *copied = Some((set_id, paths));
            ClipboardFilesOffer { set_id, file_count }
        }
        FilesChange::Cleared => {
            *copied = None;
            ClipboardFilesOffer {
                set_id: 0,
                file_count: 0,
            }
        }
    }
}

/// Elige con qué backend inyectar la entrada recibida.
///
/// En Linux se intentan **los dos** backends, empezando por el que
/// corresponde al tipo de sesión: que `XDG_SESSION_TYPE` diga `wayland` no
/// garantiza que el portal `RemoteDesktop` esté disponible (falta
/// `xdg-desktop-portal`, el usuario rechaza el permiso, o el servicio corre
/// sin bus de sesión accesible), y en una sesión Wayland casi siempre hay un
/// `XWayland` al que XTEST sí puede llegar. Al revés vale lo mismo: un
/// servicio de sistema con `XDG_SESSION_TYPE` sin definir no debería
/// quedarse sin inyectar solo porque `DISPLAY` no estaba puesto. Sin esta
/// cadena, un cliente Linux que fallara en su backend preferido terminaba el
/// proceso en vez de conectarse igual.
#[cfg_attr(windows, allow(unused_variables))]
async fn create_injector(config_dir: &Path) -> Result<ClientInjector, CoreError> {
    #[cfg(windows)]
    {
        return Ok(ClientInjector::Sync(Box::new(
            ionconnect_input::win32::WindowsInjector::new(),
        )));
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        // Escotilla de escape para comparar backends sin recompilar:
        // `IONCONNECT_INJECT_BACKEND=x11` fuerza XTEST incluso en una sesión
        // Wayland. Inyectar por XTEST es una llamada local, mientras que el
        // portal cuesta un round trip D-Bus por evento, así que en
        // compositores que reenvían XTEST desde XWayland al sistema entero
        // (GNOME/mutter, por ejemplo) forzar x11 puede ser bastante más
        // fluido. En los que no lo hacen, la inyección solo llegaría a las
        // aplicaciones X11, y por eso no es el valor por defecto.
        let forced = std::env::var("IONCONNECT_INJECT_BACKEND").ok();
        if let Some(forced) = forced.as_deref() {
            let backend = match forced {
                "x11" => Some(Backend::X11),
                "wayland" => Some(Backend::Wayland),
                other => {
                    warn!(backend = other, "IONCONNECT_INJECT_BACKEND desconocido, se ignora");
                    None
                }
            };
            if let Some(backend) = backend {
                info!(backend = backend.name(), "backend de inyección forzado por entorno");
                return connect_backend(backend, config_dir).await;
            }
        }

        // GNOME/mutter reenvía la entrada XTEST de XWayland al sistema
        // entero, así que ahí XTEST inyecta igual de completo que el portal
        // pero con una llamada local en vez de un round trip D-Bus por
        // evento — diferencia enorme de fluidez a cientos de eventos por
        // segundo. En GNOME se prefiere x11 aun en sesión Wayland; si
        // XWayland no está, `connect_backend` falla y la cadena cae al
        // portal igual que siempre. Otros compositores no garantizan ese
        // reenvío, por eso la preferencia es solo para GNOME.
        let desktop_relays_xtest = std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|desktop| {
            desktop
                .split(':')
                .any(|part| part.eq_ignore_ascii_case("gnome"))
        });

        let prefers_wayland = !desktop_relays_xtest
            && (std::env::var("XDG_SESSION_TYPE").is_ok_and(|v| v == "wayland")
                || (std::env::var_os("WAYLAND_DISPLAY").is_some()
                    && std::env::var_os("DISPLAY").is_none()));

        let (first, second) = if prefers_wayland {
            (Backend::Wayland, Backend::X11)
        } else {
            (Backend::X11, Backend::Wayland)
        };

        let first_error = match connect_backend(first, config_dir).await {
            Ok(injector) => {
                info!(backend = first.name(), "backend de inyección listo");
                return Ok(injector);
            }
            Err(err) => err,
        };
        warn!(
            backend = first.name(),
            %first_error,
            fallback = second.name(),
            "el backend de inyección preferido no está disponible, probando el otro"
        );
        return match connect_backend(second, config_dir).await {
            Ok(injector) => {
                info!(backend = second.name(), "backend de inyección listo");
                Ok(injector)
            }
            Err(second_error) => Err(CoreError::Other(format!(
                "ningún backend de inyección disponible en este equipo — {}: {first_error} / {}: {second_error}",
                first.name(),
                second.name()
            ))),
        };
    }
    #[allow(unreachable_code)]
    {
        warn!("sistema operativo sin backend de inyección conocido");
        Err(CoreError::Other(
            "sistema operativo no soportado".to_string(),
        ))
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
#[derive(Debug, Clone, Copy)]
enum Backend {
    X11,
    Wayland,
}

#[cfg(all(unix, not(target_os = "macos")))]
impl Backend {
    const fn name(self) -> &'static str {
        match self {
            Self::X11 => "x11",
            Self::Wayland => "wayland",
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
async fn connect_backend(
    backend: Backend,
    config_dir: &Path,
) -> Result<ClientInjector, CoreError> {
    match backend {
        Backend::X11 => ionconnect_input::x11::X11Injector::connect()
            .map(|injector| ClientInjector::Sync(Box::new(injector)))
            .map_err(CoreError::Input),
        Backend::Wayland => ionconnect_input::wayland::WaylandPortalInjector::connect(config_dir)
            .await
            .map(|injector| ClientInjector::WaylandPortal(Box::new(injector)))
            .map_err(CoreError::Input),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sealed(key: &UdpKey, seq: u32, x: i32, y: i32) -> Vec<u8> {
        ionconnect_network::seal_mouse_move(key, seq, x, y)
    }

    #[test]
    fn accepts_the_first_datagram_and_then_only_newer_ones() {
        let key = UdpKey::new(&[7u8; 32]).expect("32 bytes es el largo correcto");
        let mut last_seen = None;

        assert_eq!(
            accept_mouse_move(&key, &sealed(&key, 0, 10, 20), &mut last_seen),
            Some((10, 20)),
            "el primero siempre se acepta"
        );
        assert_eq!(
            accept_mouse_move(&key, &sealed(&key, 1, 11, 21), &mut last_seen),
            Some((11, 21))
        );
        // Reordenado: llega uno viejo después del nuevo.
        assert_eq!(
            accept_mouse_move(&key, &sealed(&key, 0, 99, 99), &mut last_seen),
            None,
            "un datagrama viejo no debería moverse el cursor hacia atrás"
        );
        // Repetido exacto del último aceptado.
        assert_eq!(
            accept_mouse_move(&key, &sealed(&key, 1, 11, 21), &mut last_seen),
            None
        );
    }

    #[test]
    fn a_corrupt_datagram_is_discarded_without_touching_the_freshness_state() {
        let key = UdpKey::new(&[7u8; 32]).expect("32 bytes es el largo correcto");
        let mut last_seen = None;
        assert_eq!(
            accept_mouse_move(&key, &sealed(&key, 5, 1, 2), &mut last_seen),
            Some((1, 2))
        );

        assert_eq!(accept_mouse_move(&key, b"basura", &mut last_seen), None);
        // El estado quedó intacto: el siguiente legítimo sigue entrando.
        assert_eq!(
            accept_mouse_move(&key, &sealed(&key, 6, 3, 4), &mut last_seen),
            Some((3, 4))
        );
    }

    /// Registra lo inyectado en un `Vec` compartido: `ClientInjector` toma
    /// el inyector por `Box`, así que el test necesita seguir viendo lo que
    /// pasó desde afuera.
    #[derive(Clone, Default)]
    struct RecordingInjector {
        injected: Arc<std::sync::Mutex<Vec<CapturedEvent>>>,
    }

    impl RecordingInjector {
        fn events(&self) -> Vec<CapturedEvent> {
            self.injected.lock().expect("lock sano").clone()
        }
    }

    impl InputInjector for RecordingInjector {
        fn inject(&mut self, event: &CapturedEvent) -> Result<(), ionconnect_input::InputError> {
            self.injected.lock().expect("lock sano").push(*event);
            Ok(())
        }
    }

    /// Canal de salida para las pruebas que no generan archivos arrastrados.
    fn unused_outgoing() -> mpsc::Sender<Message> {
        mpsc::channel(1).0
    }

    fn recording() -> (RecordingInjector, ClientInjector) {
        let recorder = RecordingInjector::default();
        let injector = ClientInjector::Sync(Box::new(recorder.clone()));
        (recorder, injector)
    }

    #[tokio::test]
    async fn release_all_is_a_noop_when_nothing_is_held() {
        let mut held = HeldInput::default();
        let (recorder, mut injector) = recording();
        held.release_all(&mut injector).await;
        assert!(recorder.events().is_empty());
    }

    #[tokio::test]
    async fn tracks_and_releases_a_key_left_pressed() {
        let mut held = HeldInput::default();
        held.track(&CapturedEvent::Key {
            keycode: 30,
            modifiers: KeyModifiers::NONE,
            pressed: true,
        });

        let (recorder, mut injector) = recording();
        held.release_all(&mut injector).await;

        assert_eq!(
            recorder.events(),
            vec![CapturedEvent::Key {
                keycode: 30,
                modifiers: KeyModifiers::NONE,
                pressed: false,
            }]
        );
        // Ya se liberó — un segundo `release_all` no debería mandar nada de nuevo.
        let (recorder, mut injector) = recording();
        held.release_all(&mut injector).await;
        assert!(recorder.events().is_empty());
    }

    #[tokio::test]
    async fn a_matching_release_clears_the_held_key_before_disconnect() {
        let mut held = HeldInput::default();
        held.track(&CapturedEvent::Key {
            keycode: 30,
            modifiers: KeyModifiers::NONE,
            pressed: true,
        });
        held.track(&CapturedEvent::Key {
            keycode: 30,
            modifiers: KeyModifiers::NONE,
            pressed: false,
        });

        let (recorder, mut injector) = recording();
        held.release_all(&mut injector).await;
        assert!(recorder.events().is_empty());
    }

    /// Todo lo encolado antes de arrancar la tarea se procesa en un orden
    /// determinista (el `select!` es `biased` hacia lo discreto), así que se
    /// puede afirmar la secuencia exacta: la posición más fresca coalescida
    /// se inyecta antes del click, y las intermedias nunca se inyectan.
    #[tokio::test]
    async fn injection_task_applies_the_freshest_move_before_a_click() {
        let (moves_tx, moves_rx) = watch::channel(None);
        let (discrete_tx, discrete_rx) = mpsc::channel(8);

        moves_tx.send(Some((1, 1))).expect("receiver vivo");
        moves_tx.send(Some((5, 7))).expect("receiver vivo");
        discrete_tx
            .send(Discrete::Input(CapturedEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            }))
            .await
            .expect("receiver vivo");
        discrete_tx
            .send(Discrete::Input(CapturedEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
            }))
            .await
            .expect("receiver vivo");
        drop(moves_tx);
        drop(discrete_tx);

        let (recorder, mut injector) = recording();
        injection_task(&mut injector, moves_rx, discrete_rx, unused_outgoing()).await;

        assert_eq!(
            recorder.events(),
            vec![
                // La (1, 1) intermedia coalesció: nunca se inyecta.
                CapturedEvent::MouseMove { x: 5, y: 7 },
                CapturedEvent::MouseButton {
                    button: MouseButton::Left,
                    pressed: true,
                },
                CapturedEvent::MouseButton {
                    button: MouseButton::Left,
                    pressed: false,
                },
                // El release ya llegó por la cola — `release_all` no duplica.
            ]
        );
    }

    /// Si la sesión se corta con una tecla a medio presionar, la propia
    /// tarea la libera al terminar (antes esto vivía en `session_loop`).
    #[tokio::test]
    async fn injection_task_releases_held_keys_on_shutdown() {
        let (moves_tx, moves_rx) = watch::channel(None);
        let (discrete_tx, discrete_rx) = mpsc::channel(8);

        discrete_tx
            .send(Discrete::Input(CapturedEvent::Key {
                keycode: 30,
                modifiers: KeyModifiers::NONE,
                pressed: true,
            }))
            .await
            .expect("receiver vivo");
        drop(moves_tx);
        drop(discrete_tx);

        let (recorder, mut injector) = recording();
        injection_task(&mut injector, moves_rx, discrete_rx, unused_outgoing()).await;

        assert_eq!(
            recorder.events(),
            vec![
                CapturedEvent::Key {
                    keycode: 30,
                    modifiers: KeyModifiers::NONE,
                    pressed: true,
                },
                CapturedEvent::Key {
                    keycode: 30,
                    modifiers: KeyModifiers::NONE,
                    pressed: false,
                },
            ]
        );
    }

    #[tokio::test]
    async fn tracks_and_releases_a_held_mouse_button() {
        let mut held = HeldInput::default();
        held.track(&CapturedEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        });

        let (recorder, mut injector) = recording();
        held.release_all(&mut injector).await;

        assert_eq!(
            recorder.events(),
            vec![CapturedEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
            }]
        );
    }
}
