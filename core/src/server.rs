use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ionconnect_clipboard::{ArboardProvider, ClipboardWatcher, FilesChange};
use ionconnect_config::Settings;
use ionconnect_crypto::PairingMode;
use ionconnect_network::{Discovery, UdpKey, accept_tls};
use ionconnect_protocol::{
    Authentication, ClipboardMime, ClipboardSync, FileBatchKind, Message,
};
use ionconnect_screen::{Layout, MonitorGeometry, ScreenEdge, VirtualDesktop};
use ionconnect_shared::DeviceId;
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::clipboard_files::{ClipboardFiles, request_offered, run_control_events};
use crate::display::LocalDisplay;
use crate::error::CoreError;
use crate::identity::local_device_id;
use crate::peer_id;
use crate::routing::Routing;
use crate::trust_store::FileTrustStore;
use crate::udp_peers::{UDP_KEY_LABEL, UdpPeers};

/// Geometría de pantalla asumida para cada peer cuando no hay un mecanismo
/// de intercambio de geometría real (fase futura): la misma resolución que
/// la pantalla local. Los cruces de borde siguen funcionando correctamente
/// como máquina de estados; lo único que puede no ser exacto es el punto
/// preciso de reingreso si el equipo remoto tiene una resolución distinta.
fn peer_desktop(local_geometry: MonitorGeometry) -> VirtualDesktop {
    VirtualDesktop::new(vec![local_geometry])
}

/// Corre este equipo como servidor: el que tiene el mouse/teclado físico.
/// Acepta conexiones de los equipos configurados en `settings.peers`,
/// autentica cada una, y expone un [`Routing`] + [`Layout`] para que el
/// llamador conecte la sesión de captura de entrada (específica de SO,
/// ver `input_session`).
///
/// # Errors
///
/// Devuelve [`CoreError`] si falla el bind del listener, la identidad TLS,
/// o el trust store.
pub async fn run_server(
    settings: Settings,
    config_dir: &Path,
    local_display: LocalDisplay,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<(), CoreError> {
    let LocalDisplay {
        geometry: local_geometry,
        backend,
    } = local_display;
    let identity = crate::identity::load_or_generate_identity(config_dir)?;
    let local_device = local_device_id(&identity);
    info!(device_id = %local_device, "identidad local cargada");

    let trust_store = Arc::new(FileTrustStore::load(
        config_dir.join("trusted_fingerprints"),
    )?);
    let pairing_mode = to_crypto_pairing_mode(settings.pairing_mode);

    info!(
        width = local_geometry.width,
        height = local_geometry.height,
        "geometría local detectada"
    );
    let mut layout = Layout::new();
    layout.set_desktop(local_device, peer_desktop(local_geometry));
    let mut known_peers: HashMap<DeviceId, String> = HashMap::new();
    let mut peer_edges: Vec<(DeviceId, ScreenEdge)> = Vec::new();
    for peer in &settings.peers {
        let Some(peer_device) = peer_id::from_hex(&peer.device_id) else {
            warn!(device_id = %peer.device_id, "device_id de peer mal formado, se ignora");
            continue;
        };
        layout.set_desktop(peer_device, peer_desktop(local_geometry));
        layout.link_mirrored(local_device, peer.edge, peer_device);
        known_peers.insert(peer_device, peer.name.clone());
        peer_edges.push((peer_device, peer.edge));
        info!(name = %peer.name, edge = ?peer.edge, "borde de hand-off configurado");
    }

    let server_config = ionconnect_crypto::server_config(&identity, trust_store, pairing_mode)?;
    let listener = TcpListener::bind(("0.0.0.0", settings.listen_port)).await?;
    info!(
        port = settings.listen_port,
        "escuchando conexiones de peers"
    );

    // Mismo número de puerto que el TCP: los namespaces UDP/TCP del SO son
    // independientes, así que no chocan, y el usuario solo tiene que abrir
    // un puerto en el firewall para las dos cosas. Ver `crate::udp_peers`
    // para por qué el `MouseMove` continuo viaja por acá en vez de por la
    // conexión TCP+TLS de siempre.
    let udp_socket = Arc::new(UdpSocket::bind(("0.0.0.0", settings.listen_port)).await?);
    let udp_peers = Arc::new(UdpPeers::new(udp_socket));

    // Se mantiene viva mientras dure el servidor: al soltarla, `mdns-sd`
    // deja de anunciar el servicio.
    let _discovery = if settings.discovery_enabled {
        let discovery = Discovery::new()?;
        discovery.advertise(
            &settings.device_name,
            &peer_id::to_hex(local_device),
            settings.listen_port,
        )?;
        Some(discovery)
    } else {
        None
    };

    let routing = Arc::new(Routing::new());
    let clipboard = Arc::new(AsyncMutex::new(ClipboardWatcher::new(
        ArboardProvider::new().map_err(|e| CoreError::Other(e.to_string()))?,
    )));

    // Archivos copiados/arrastrados entre equipos: el estado compartido y
    // el canal por el que la sesión de captura avisa los cruces de borde
    // (ver `crate::clipboard_files`).
    let clipboard_files = Arc::new(ClipboardFiles::new());
    let (control_tx, control_rx) = mpsc::unbounded_channel();
    tokio::spawn(run_control_events(
        control_rx,
        clipboard_files.clone(),
        routing.clone(),
    ));

    tokio::spawn(broadcast_local_clipboard_changes(
        clipboard.clone(),
        routing.clone(),
        clipboard_files.clone(),
    ));

    // Canal IPC local: la GUI le pide a este proceso que mande archivos a
    // los peers conectados (ver `file_transfer::serve_ipc_file_sends`).
    tokio::spawn(crate::file_transfer::serve_ipc_file_sends(
        config_dir.join("ipc.token"),
        crate::file_transfer::FileSink::Broadcast(routing.clone()),
    ));
    // Crea `<Escritorio>/ionconnect` ya, para que el usuario la vea.
    tokio::spawn(crate::file_transfer::ensure_transfer_dir());

    let handoff = Arc::new(std::sync::Mutex::new(crate::handoff::HandoffState::new(
        layout,
        local_device,
    )));

    // Copia del `Routing` para el aviso de apagado — el resto de los clones
    // se mueven a las tareas de captura/aceptación.
    let shutdown_routing = routing.clone();

    // El accept-loop no toca nada del backend de captura, así que es
    // seguro moverlo a una tarea de fondo con `tokio::spawn` en todos los
    // casos — a diferencia de la sesión Wayland (ver más abajo), que por
    // los internos de `reis` no es `Send` y tiene que quedarse en la
    // tarea/hilo que la conectó.
    let accept_handle = tokio::spawn(accept_connections(
        listener,
        server_config,
        local_device,
        settings.device_name.clone(),
        Arc::new(known_peers),
        routing.clone(),
        udp_peers.clone(),
        clipboard,
        handoff.clone(),
        clipboard_files,
    ));

    match backend {
        crate::display::CaptureBackend::Unsupported => {
            tracing::error!(
                "no hay backend de captura de entrada disponible en este equipo — no va a capturar ni reenviar entrada"
            );
            drop(control_tx);
            tokio::select! {
                result = propagate_task(accept_handle) => result?,
                _ = shutdown.changed() => announce_shutdown(&shutdown_routing).await,
            }
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        crate::display::CaptureBackend::X11 => {
            tokio::task::spawn_blocking(move || {
                if let Err(err) =
                    crate::input_session::run_x11_input_session(
                        &handoff,
                        &routing,
                        &udp_peers,
                        control_tx,
                    )
                {
                    tracing::error!(%err, "la sesión de captura de entrada terminó con error");
                }
            });
            tokio::select! {
                result = propagate_task(accept_handle) => result?,
                _ = shutdown.changed() => announce_shutdown(&shutdown_routing).await,
            }
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        crate::display::CaptureBackend::Wayland(session) => {
            let barriers: Vec<ionconnect_input::wayland::BarrierSpec> = peer_edges
                .iter()
                .enumerate()
                .map(|(index, (_device, edge))| {
                    #[allow(clippy::cast_possible_truncation)]
                    let id = index as u32 + 1;
                    barrier_for_edge(id, local_geometry, *edge)
                })
                .collect();
            // Corre inline (nunca `tokio::spawn`) para no necesitar que
            // `WaylandCaptureSession` sea `Send` — cruza igual que el
            // accept-loop vía `select!`, así un error en cualquiera de
            // los dos termina `run_server`.
            tokio::select! {
                result = propagate_task(accept_handle) => result?,
                result = crate::input_session::run_wayland_input_session(session, barriers, handoff, routing, udp_peers, control_tx) => {
                    if let Err(err) = result {
                        tracing::error!(%err, "la sesión de captura Wayland terminó con error");
                    }
                }
                _ = shutdown.changed() => announce_shutdown(&shutdown_routing).await,
            }
        }
    }
    Ok(())
}

/// Avisa a cada peer conectado que el servidor se apaga a propósito, para
/// que su cliente termine sin reintentar (ver [`DISCONNECT_SHUTDOWN`]).
/// Espera un instante a que los frames salgan antes de que `run_server`
/// devuelva y se cierren los sockets.
async fn announce_shutdown(routing: &Routing) {
    info!("apagado: avisando a los peers con Disconnect");
    routing.broadcast(&Message::Disconnect(ionconnect_protocol::Disconnect {
        code: ionconnect_protocol::DISCONNECT_SHUTDOWN,
        reason: "el servidor se está apagando".to_string(),
    }));
    tokio::time::sleep(Duration::from_millis(250)).await;
}

async fn propagate_task(handle: tokio::task::JoinHandle<Result<(), CoreError>>) -> Result<(), CoreError> {
    handle
        .await
        .map_err(|e| CoreError::Other(e.to_string()))?
}

#[allow(clippy::too_many_arguments)]
async fn accept_connections(
    listener: TcpListener,
    server_config: Arc<rustls::ServerConfig>,
    local_device: DeviceId,
    device_name: String,
    known_peers: Arc<HashMap<DeviceId, String>>,
    routing: Arc<Routing>,
    udp_peers: Arc<UdpPeers>,
    clipboard: Arc<AsyncMutex<ClipboardWatcher<ArboardProvider>>>,
    handoff: Arc<std::sync::Mutex<crate::handoff::HandoffState>>,
    clipboard_files: Arc<ClipboardFiles>,
) -> Result<(), CoreError> {
    loop {
        let (tcp, addr) = listener.accept().await?;
        let server_config = server_config.clone();
        let known_peers = known_peers.clone();
        let routing = routing.clone();
        let udp_peers = udp_peers.clone();
        let clipboard = clipboard.clone();
        let device_name = device_name.clone();
        let handoff = handoff.clone();
        let clipboard_files = clipboard_files.clone();

        tokio::spawn(async move {
            let result = handle_peer_connection(
                tcp,
                server_config,
                local_device,
                device_name,
                known_peers,
                routing,
                udp_peers,
                clipboard,
                handoff,
                clipboard_files,
            )
            .await;
            if let Err(err) = result {
                warn!(%addr, %err, "conexión de peer terminó con error");
            }
        });
    }
}

/// Posición de la barrera del portal `InputCapture` correspondiente al
/// borde `edge` de `bounds` — misma convención que usan los ejemplos de
/// `ashpd`/`reis`: el lado "externo" (el que da hacia afuera de la
/// pantalla) va sin restar 1, el lado que corre a lo largo del borde sí.
#[cfg(all(unix, not(target_os = "macos")))]
fn barrier_for_edge(
    id: u32,
    bounds: MonitorGeometry,
    edge: ScreenEdge,
) -> ionconnect_input::wayland::BarrierSpec {
    use ionconnect_input::wayland::BarrierSpec;
    match edge {
        ScreenEdge::Left => BarrierSpec {
            id,
            x1: bounds.left(),
            y1: bounds.top(),
            x2: bounds.left(),
            y2: bounds.bottom() - 1,
        },
        ScreenEdge::Right => BarrierSpec {
            id,
            x1: bounds.right(),
            y1: bounds.top(),
            x2: bounds.right(),
            y2: bounds.bottom() - 1,
        },
        ScreenEdge::Top => BarrierSpec {
            id,
            x1: bounds.left(),
            y1: bounds.top(),
            x2: bounds.right() - 1,
            y2: bounds.top(),
        },
        ScreenEdge::Bottom => BarrierSpec {
            id,
            x1: bounds.left(),
            y1: bounds.bottom(),
            x2: bounds.right() - 1,
            y2: bounds.bottom(),
        },
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_peer_connection(
    tcp: TcpStream,
    server_config: Arc<rustls::ServerConfig>,
    local_device: DeviceId,
    device_name: String,
    known_peers: Arc<HashMap<DeviceId, String>>,
    routing: Arc<Routing>,
    udp_peers: Arc<UdpPeers>,
    clipboard: Arc<AsyncMutex<ClipboardWatcher<ArboardProvider>>>,
    handoff: Arc<std::sync::Mutex<crate::handoff::HandoffState>>,
    clipboard_files: Arc<ClipboardFiles>,
) -> Result<(), CoreError> {
    // Hace falta antes de mover `tcp` a `accept_tls`: es la IP que se
    // combina con el puerto que reporte el cliente en `UdpHello` para armar
    // el destino UDP (ver más abajo) — el cliente no tiene forma de conocer
    // su propia IP tal como la ve el servidor (NAT, múltiples interfaces).
    let peer_ip = tcp.peer_addr()?.ip();

    let mut conn = accept_tls(tcp, server_config).await?;

    let Some(Message::Authentication(auth)) = conn.recv().await? else {
        return Err(CoreError::Other(
            "se esperaba Authentication como primer mensaje".to_string(),
        ));
    };
    if !known_peers.contains_key(&auth.device_id) {
        return Err(CoreError::Other(format!(
            "peer no configurado: {}",
            auth.device_id
        )));
    }

    conn.send(Message::Authentication(Authentication {
        device_id: local_device,
        device_name,
        protocol_version: 1,
        cert_fingerprint: [0u8; 32],
    }))
    .await?;

    info!(device_id = %auth.device_id, name = %auth.device_name, "peer autenticado");

    // Se deriva una sola vez por sesión TLS, apenas termina el handshake —
    // sin RTT extra, hereda la autenticación TOFU mutua. Ver
    // `network::udp_codec` para el porqué de este mecanismo.
    let udp_key = {
        let mut key_bytes = [0u8; 32];
        conn.get_ref()
            .get_ref()
            .1
            .export_keying_material(&mut key_bytes, UDP_KEY_LABEL, None)
            .map_err(|e| CoreError::Other(format!("no se pudo derivar la clave UDP: {e}")))?;
        Arc::new(UdpKey::new(&key_bytes).map_err(CoreError::Network)?)
    };

    // Trozos de archivo: cola aparte y acotada para que nunca se adelanten
    // a una tecla ni se acumulen en memoria — ver `Routing`. Se registra
    // antes que la de control: el peer recién figura como conectado con
    // esta, así ningún envío lo ve a medias y manda trozos por control.
    let (bulk_tx, mut bulk_rx) = mpsc::channel(BULK_QUEUE_CAPACITY);
    routing.register_bulk(auth.device_id, bulk_tx);
    let (tx, mut rx) = mpsc::unbounded_channel();
    routing.register(auth.device_id, tx);

    // Transferencias entrantes de este peer — se van escribiendo a
    // `<Escritorio>/ionconnect/`. `transfer_id` es del emisor, así que un
    // mapa por conexión no colisiona.
    let mut incoming_files =
        crate::file_transfer::IncomingFiles::new(crate::file_transfer::default_transfer_dir());

    // El resultado se captura en vez de propagar con `?` directo: si se
    // devolviera temprano en un error de red (p. ej. el peer cerró sin
    // `close_notify` de TLS, o un RST), el `unregister`/log de más abajo
    // nunca correrían y el peer quedaría fantasma en `Routing`/`UdpPeers` —
    // visible como "conectado" en la GUI para siempre. Con esto, cualquier
    // desconexión (limpia o por error) pasa por el mismo cleanup.
    let remote_text = spawn_remote_text_applier(clipboard.clone());
    let session_result: Result<(), CoreError> = 'session: loop {
        tokio::select! {
            // En orden: primero lo que el usuario está tecleando/clickeando
            // hacia este peer, después lo que llega de él, y recién con
            // ambos vacíos el próximo trozo de archivo. Así una
            // transferencia grande no mete lag en el teclado.
            biased;
            Some(outgoing) = rx.recv() => {
                if let Err(err) = conn.send(outgoing).await {
                    break 'session Err(err.into());
                }
            }
            incoming = conn.recv() => {
                let incoming = match incoming {
                    Ok(v) => v,
                    Err(err) => break 'session Err(err.into()),
                };
                match incoming {
                    Some(Message::ClipboardSync(sync)) => {
                        // Sin esperar: ver `spawn_remote_text_applier`.
                        if let Ok(text) = String::from_utf8(sync.data) {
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
                        if let Some(batch) = incoming_files.on_batch_end(end).await
                            && batch.kind == FileBatchKind::Clipboard
                        {
                            // Lo que copiaron en el peer ya está en disco:
                            // se publica en el portapapeles local y queda
                            // disponible para los demás peers.
                            if publish_received_files(&clipboard, batch.paths.clone()).await {
                                clipboard_files.received_from(auth.device_id, batch.paths);
                            }
                        }
                    }
                    Some(Message::ClipboardFilesOffer(offer)) => {
                        clipboard_files.remote_offered(auth.device_id, offer.set_id);
                        // Normalmente se piden cuando el control vuelve de
                        // ese peer (ver `clipboard_files`). Si el control ya
                        // está acá —copiaron con el teclado propio de ese
                        // equipo— no va a haber cruce que lo dispare.
                        let control_is_there = handoff
                            .lock()
                            .expect("el lock de handoff no debería estar envenenado")
                            .active()
                            == crate::handoff::Active::Remote(auth.device_id);
                        if !control_is_there {
                            request_offered(&clipboard_files, &routing, auth.device_id);
                        }
                    }
                    Some(Message::DisplayGeometry(geometry)) => {
                        let effective = {
                            let mut guard = handoff
                                .lock()
                                .expect("el lock de handoff no debería estar envenenado");
                            guard.update_peer_geometry(
                                auth.device_id,
                                VirtualDesktop::new(vec![MonitorGeometry::new(
                                    0,
                                    0,
                                    geometry.width,
                                    geometry.height,
                                )]),
                            );
                            guard.peer_bounds(auth.device_id)
                        };
                        // Se loguea el rectángulo que quedó vigente, no solo el
                        // que llegó: cuando el cursor se frena antes del borde
                        // físico del peer, esta línea es la que distingue "el
                        // servidor nunca recibió la resolución real y sigue
                        // asumiendo la suya" de un problema de layout.
                        info!(
                            device_id = %auth.device_id,
                            width = geometry.width,
                            height = geometry.height,
                            ?effective,
                            "resolución real del peer aplicada"
                        );
                    }
                    Some(Message::UdpHello(hello)) => {
                        let addr = std::net::SocketAddr::new(peer_ip, hello.port);
                        info!(
                            device_id = %auth.device_id,
                            %addr,
                            "peer registrado para MouseMove por UDP"
                        );
                        udp_peers.register(auth.device_id, addr, udp_key.clone());
                    }
                    Some(Message::Disconnect(_)) | None => break 'session Ok(()),
                    _ => {}
                }
            }
            Some(chunk) = bulk_rx.recv() => {
                if let Err(err) = conn.send(chunk).await {
                    break 'session Err(err.into());
                }
            }
        }
    };

    incoming_files.abort_all().await;
    clipboard_files.forget(auth.device_id);
    routing.unregister(auth.device_id);
    udp_peers.unregister(auth.device_id);
    info!(device_id = %auth.device_id, "peer desconectado");
    session_result
}

/// Cada lectura va a un hilo bloqueante porque leer el portapapeles es una
/// llamada síncrona que habla con el servidor X/compositor y puede tardar
/// cientos de milisegundos si la aplicación que lo posee está ocupada. Hecho
/// directamente sobre la tarea async, eso bloquea un hilo del runtime
/// mientras retiene el mutex del portapapeles, y con él a cualquier peer que
/// justo esté aplicando un cambio remoto.
async fn broadcast_local_clipboard_changes(
    clipboard: Arc<AsyncMutex<ClipboardWatcher<ArboardProvider>>>,
    routing: Arc<Routing>,
    clipboard_files: Arc<ClipboardFiles>,
) {
    let mut ticker = tokio::time::interval(Duration::from_millis(500));
    loop {
        ticker.tick().await;
        let clipboard = clipboard.clone();
        let polled =
            tokio::task::spawn_blocking(move || clipboard.blocking_lock().poll_all()).await;
        match polled {
            Ok(Ok(change)) => {
                if let Some(text) = change.text {
                    routing.broadcast(&Message::ClipboardSync(ClipboardSync {
                        mime: ClipboardMime::Text,
                        data: text.into_bytes(),
                    }));
                }
                // Los archivos copiados no se difunden: quedan anotados y
                // viajan cuando el cursor cruza a otro equipo.
                match change.files {
                    Some(FilesChange::Copied(paths)) => {
                        info!(count = paths.len(), "archivos copiados en este equipo");
                        clipboard_files.local_copied(paths);
                    }
                    Some(FilesChange::Cleared) => clipboard_files.local_cleared(),
                    None => {}
                }
            }
            Ok(Err(err)) => warn!(%err, "error leyendo el portapapeles"),
            Err(err) => {
                warn!(%err, "la tarea de lectura del portapapeles terminó mal");
                break;
            }
        }
    }
}

/// Cuántos mensajes de archivo (trozos de hasta `CHUNK_SIZE`, 128 KiB) se
/// encolan por peer antes de frenar la lectura del disco: ~512 KiB, lo
/// justo para que la red no se quede sin datos entre lectura y lectura.
const BULK_QUEUE_CAPACITY: usize = 4;

/// Arranca la tarea que aplica al portapapeles local el texto copiado en el
/// peer, y devuelve por dónde mandárselo.
///
/// El bucle de sesión no puede esperar esto: `apply_remote_change` es una
/// llamada síncrona al servidor X/compositor, y el mutex lo tiene tomado la
/// tarea de sondeo mientras lee (`poll_all`, que puede tardar cientos de
/// milisegundos). Un `lock().await` ahí dentro congelaba ese `select!` — en
/// el cliente, la inyección de teclas y clics; en el servidor, el envío
/// hacia el peer de lo que se está tecleando — cada vez que se copiaba algo.
///
/// `watch` y no una cola: del portapapeles solo importa el último valor, así
/// que mandar nunca espera ni se llena, y si llegan dos copias seguidas
/// mientras se aplica una, la intermedia se descarta en vez de pisar a la
/// más nueva fuera de orden. La tarea termina sola al dropearse el emisor
/// (fin de la sesión).
pub(crate) fn spawn_remote_text_applier(
    clipboard: Arc<AsyncMutex<ClipboardWatcher<ArboardProvider>>>,
) -> tokio::sync::watch::Sender<Option<String>> {
    let (tx, mut rx) = tokio::sync::watch::channel(None::<String>);
    tokio::spawn(async move {
        while rx.changed().await.is_ok() {
            let Some(text) = rx.borrow_and_update().clone() else {
                continue;
            };
            let clipboard = clipboard.clone();
            let applied = tokio::task::spawn_blocking(move || {
                clipboard.blocking_lock().apply_remote_change(text)
            })
            .await;
            match applied {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    warn!(%err, "no se pudo aplicar el texto copiado en el otro equipo");
                }
                Err(err) => warn!(%err, "la tarea de escritura del portapapeles terminó mal"),
            }
        }
    });
    tx
}

/// Publica en el portapapeles local los archivos recibidos de un peer.
/// Devuelve `false` (y lo deja en el log) si el portapapeles no se pudo
/// escribir. Va a un hilo bloqueante por el mismo motivo que la lectura.
pub(crate) async fn publish_received_files(
    clipboard: &Arc<AsyncMutex<ClipboardWatcher<ArboardProvider>>>,
    paths: Vec<std::path::PathBuf>,
) -> bool {
    let count = paths.len();
    let clipboard = clipboard.clone();
    let applied =
        tokio::task::spawn_blocking(move || clipboard.blocking_lock().apply_remote_files(paths))
            .await;
    match applied {
        Ok(Ok(())) => {
            info!(count, "archivos copiados en el otro equipo listos para pegar");
            true
        }
        Ok(Err(err)) => {
            warn!(%err, "no se pudieron publicar los archivos recibidos en el portapapeles");
            false
        }
        Err(err) => {
            warn!(%err, "la tarea de escritura del portapapeles terminó mal");
            false
        }
    }
}

pub(crate) const fn to_crypto_pairing_mode(
    preference: ionconnect_config::PairingModePreference,
) -> PairingMode {
    match preference {
        ionconnect_config::PairingModePreference::AutoTrustOnFirstUse => {
            PairingMode::AutoTrustOnFirstUse
        }
        ionconnect_config::PairingModePreference::RejectUnknown => PairingMode::RejectUnknown,
    }
}

#[cfg(test)]
mod tests {
    use ionconnect_crypto::{Identity, InMemoryTrustStore, TrustStore};
    use ionconnect_protocol::MouseMove;
    use tokio::net::TcpListener;

    use super::*;

    /// Ejercita `handle_peer_connection` de punta a punta sobre un
    /// loopback TCP+TLS real: handshake de autenticación, registro en
    /// `Routing`, y reenvío efectivo de un `MouseMove` a través de la
    /// conexión ya autenticada. No pasa por `input_session` (eso necesita
    /// un servidor X real, ver `input` crate) — lo que se prueba acá es la
    /// plomería de red/enrutamiento que sí es nueva de este crate.
    #[tokio::test]
    async fn authenticated_peer_receives_routed_mouse_move() {
        let server_identity = Identity::generate().expect("generar no debería fallar");
        let client_identity = Identity::generate().expect("generar no debería fallar");
        let server_device = local_device_id(&server_identity);
        let client_device = local_device_id(&client_identity);

        let server_trust = Arc::new(InMemoryTrustStore::new());
        server_trust.trust(client_identity.fingerprint());
        let client_trust = Arc::new(InMemoryTrustStore::new());
        client_trust.trust(server_identity.fingerprint());

        let server_config = ionconnect_crypto::server_config(
            &server_identity,
            server_trust,
            PairingMode::RejectUnknown,
        )
        .expect("configuración de servidor válida");
        let client_config = ionconnect_crypto::client_config(
            &client_identity,
            client_trust,
            PairingMode::RejectUnknown,
        )
        .expect("configuración de cliente válida");

        let mut known_peers = HashMap::new();
        known_peers.insert(client_device, "cliente-de-prueba".to_string());
        let routing = Arc::new(Routing::new());
        let udp_socket = Arc::new(
            UdpSocket::bind("127.0.0.1:0")
                .await
                .expect("bind UDP no debería fallar"),
        );
        let udp_peers = Arc::new(UdpPeers::new(udp_socket));
        let clipboard = Arc::new(AsyncMutex::new(ClipboardWatcher::new(
            ArboardProvider::new().expect("abrir el portapapeles no debería fallar"),
        )));
        let handoff = Arc::new(std::sync::Mutex::new(crate::handoff::HandoffState::new(
            Layout::new(),
            server_device,
        )));

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind no debería fallar");
        let addr = listener.local_addr().expect("dirección local esperada");

        let handoff_check = handoff.clone();
        let server_task = tokio::spawn({
            let routing = routing.clone();
            async move {
                let (tcp, _) = listener.accept().await.expect("accept no debería fallar");
                handle_peer_connection(
                    tcp,
                    server_config,
                    server_device,
                    "servidor-de-prueba".to_string(),
                    Arc::new(known_peers),
                    routing,
                    udp_peers,
                    clipboard,
                    handoff,
                    Arc::new(ClipboardFiles::new()),
                )
                .await
            }
        });

        let mut client_conn = ionconnect_network::connect_tls(addr, client_config)
            .await
            .expect("el handshake TLS del cliente debería completarse");
        client_conn
            .send(Message::Authentication(Authentication {
                device_id: client_device,
                device_name: "cliente-de-prueba".to_string(),
                protocol_version: 1,
                cert_fingerprint: [0u8; 32],
            }))
            .await
            .expect("enviar Authentication no debería fallar");
        let Some(Message::Authentication(_)) =
            client_conn.recv().await.expect("recv no debería fallar")
        else {
            panic!("se esperaba Authentication del servidor");
        };

        // Simula lo que haría `input_session` tras un hand-off: enrutar un
        // MouseMove al peer recién autenticado.
        assert!(routing.send_to(client_device, Message::MouseMove(MouseMove { x: 42, y: 7 })));

        let received = client_conn
            .recv()
            .await
            .expect("recv no debería fallar")
            .expect("se esperaba un mensaje reenviado");
        assert_eq!(received, Message::MouseMove(MouseMove { x: 42, y: 7 }));

        // Trozos de archivo por la cola bulk y, detrás, una entrada por la
        // de control: la entrada tiene que salir primero aunque se encoló
        // después, y los trozos llegar todos y en orden. (El runtime del
        // test es de un hilo: el bucle del servidor recién corre en el
        // `recv` de abajo, con las dos colas ya cargadas.)
        let chunk = |n: u8| {
            Message::FileChunk(ionconnect_protocol::FileChunk {
                transfer_id: 1,
                data: vec![n; 16],
            })
        };
        for n in 0..3 {
            assert!(routing.send_bulk(client_device, chunk(n)).await);
        }
        assert!(routing.send_to(client_device, Message::MouseMove(MouseMove { x: 1, y: 2 })));
        let mut arrivals = Vec::new();
        for _ in 0..4 {
            arrivals.push(
                client_conn
                    .recv()
                    .await
                    .expect("recv no debería fallar")
                    .expect("se esperaba un mensaje reenviado"),
            );
        }
        assert_eq!(
            arrivals,
            vec![
                Message::MouseMove(MouseMove { x: 1, y: 2 }),
                chunk(0),
                chunk(1),
                chunk(2),
            ]
        );

        // El cliente reporta su resolución real (portátil chico, por
        // ejemplo) — el servidor debería reemplazar la geometría asumida
        // por esta en vez de seguir con la copia de la suya propia.
        client_conn
            .send(Message::DisplayGeometry(
                ionconnect_protocol::DisplayGeometry {
                    width: 1366,
                    height: 768,
                },
            ))
            .await
            .expect("enviar DisplayGeometry no debería fallar");

        let bounds = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(bounds) = handoff_check
                    .lock()
                    .expect("el lock de handoff no debería estar envenenado")
                    .peer_bounds(client_device)
                {
                    return bounds;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("el servidor debería haber procesado DisplayGeometry a tiempo");
        assert_eq!(bounds, MonitorGeometry::new(0, 0, 1366, 768));

        drop(client_conn);
        let _ = server_task.await;
    }
}
