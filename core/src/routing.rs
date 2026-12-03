use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use ionconnect_protocol::Message;
use ionconnect_shared::DeviceId;
use tokio::sync::mpsc::error::SendTimeoutError;
use tokio::sync::mpsc::{Sender, UnboundedSender};
use tracing::warn;

/// Tabla de a qué canal enviarle un `Message` para que llegue a cada peer
/// conectado. Cada conexión aceptada registra su propio canal al
/// autenticarse y lo retira al desconectarse; el hilo de captura de
/// entrada (que no sabe nada de sockets) solo necesita esto para reenviar
/// eventos al equipo activo.
///
/// Cada peer tiene dos colas: la de **control** (teclas, clics, hand-off;
/// sin límite, porque la captura corre en un hilo bloqueante que no puede
/// esperar) y la de **bulk** (trozos de archivo; acotada). Con una sola
/// cola sin límite, un archivo se leía de disco entero hacia la RAM y cada
/// tecla quedaba esperando detrás de todos sus trozos. Ahora el bucle de
/// envío de la conexión atiende primero control (ver
/// `server::handle_peer_connection`) y la cola acotada frena la lectura del
/// archivo al ritmo de la red.
#[derive(Default)]
pub struct Routing {
    senders: Mutex<HashMap<DeviceId, UnboundedSender<Message>>>,
    bulk: Mutex<HashMap<DeviceId, Sender<Message>>>,
}

impl Routing {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&self, device: DeviceId, sender: UnboundedSender<Message>) {
        self.senders
            .lock()
            .expect("el lock de routing no debería estar envenenado")
            .insert(device, sender);
    }

    /// Registra la cola acotada para los mensajes de archivo de `device`
    /// (ver [`Routing::send_bulk`]).
    pub fn register_bulk(&self, device: DeviceId, sender: Sender<Message>) {
        self.bulk
            .lock()
            .expect("el lock de routing no debería estar envenenado")
            .insert(device, sender);
    }

    pub fn unregister(&self, device: DeviceId) {
        self.senders
            .lock()
            .expect("el lock de routing no debería estar envenenado")
            .remove(&device);
        self.bulk
            .lock()
            .expect("el lock de routing no debería estar envenenado")
            .remove(&device);
    }

    /// `true` si `device` tiene una conexión registrada en este momento —
    /// usado por la sesión de captura para detectar que el peer al que le
    /// cedió el control se desconectó, y así recuperar el control local en
    /// vez de quedarse esperando para siempre a un peer que ya no existe.
    #[must_use]
    pub fn is_connected(&self, device: DeviceId) -> bool {
        self.senders
            .lock()
            .expect("el lock de routing no debería estar envenenado")
            .contains_key(&device)
    }

    /// Intenta enviar `message` a `device`. `false` si no hay ninguna
    /// conexión activa para ese peer en este momento (ya se desconectó, o
    /// todavía no terminó de autenticarse).
    pub fn send_to(&self, device: DeviceId, message: Message) -> bool {
        let senders = self
            .senders
            .lock()
            .expect("el lock de routing no debería estar envenenado");
        senders
            .get(&device)
            .is_some_and(|sender| sender.send(message).is_ok())
    }

    /// Envía `message` a todos los peers conectados — usado para
    /// propagar cambios de portapapeles, que no dependen de cuál pantalla
    /// está activa.
    pub fn broadcast(&self, message: &Message) {
        let senders = self
            .senders
            .lock()
            .expect("el lock de routing no debería estar envenenado");
        for sender in senders.values() {
            let _ = sender.send(message.clone());
        }
    }

    /// Los peers conectados en este momento.
    #[must_use]
    pub fn connected_devices(&self) -> Vec<DeviceId> {
        self.senders
            .lock()
            .expect("el lock de routing no debería estar envenenado")
            .keys()
            .copied()
            .collect()
    }

    /// Envía un mensaje de transferencia de archivo a `device` por su cola
    /// acotada, esperando si está llena: así quien lee el archivo va al
    /// ritmo de la red en vez de cargarlo entero en memoria. Si el peer no
    /// registró cola bulk, cae a la de control.
    ///
    /// `false` si el peer no está, o si su cola no aceptó nada en
    /// [`BULK_STALL_TIMEOUT`]: entonces está colgado (p. ej. un equipo que
    /// se suspendió sin cerrar la conexión, que TCP tarda ~15 min en dar por
    /// muerta) y quien envía tiene que dejar de esperarlo.
    pub async fn send_bulk(&self, device: DeviceId, message: Message) -> bool {
        self.send_bulk_within(device, message, BULK_STALL_TIMEOUT)
            .await
    }

    async fn send_bulk_within(
        &self,
        device: DeviceId,
        message: Message,
        patience: Duration,
    ) -> bool {
        // Se clona el emisor y se suelta el lock antes de esperar: un
        // `std::sync::Mutex` tomado a través de un `await` frenaría a
        // cualquier otro hilo que registre o retire peers.
        let bulk = self
            .bulk
            .lock()
            .expect("el lock de routing no debería estar envenenado")
            .get(&device)
            .cloned();
        let Some(sender) = bulk else {
            return self.send_to(device, message);
        };
        match sender.send_timeout(message, patience).await {
            Ok(()) => true,
            Err(SendTimeoutError::Timeout(_)) => {
                warn!(%device, "el equipo no recibe datos hace rato — se deja de mandarle este envío");
                false
            }
            Err(SendTimeoutError::Closed(_)) => false,
        }
    }

    /// [`Routing::send_bulk`] a cada peer de `peers`, que es la lista con que
    /// arrancó la transferencia: un peer que se conecta a mitad de camino no
    /// recibe trozos de un archivo cuyo anuncio no vio. Los que fallan
    /// (desconectados o colgados) se sacan de `peers` para el resto del
    /// envío — si no, uno colgado frenaba la transferencia a todos los demás.
    pub async fn broadcast_bulk(&self, peers: &mut Vec<DeviceId>, message: &Message) {
        self.broadcast_bulk_within(peers, message, BULK_STALL_TIMEOUT)
            .await;
    }

    async fn broadcast_bulk_within(
        &self,
        peers: &mut Vec<DeviceId>,
        message: &Message,
        patience: Duration,
    ) {
        let mut index = 0;
        while let Some(&device) = peers.get(index) {
            if self
                .send_bulk_within(device, message.clone(), patience)
                .await
            {
                index += 1;
            } else {
                peers.remove(index);
            }
        }
    }
}

/// Cuánto se espera a que la cola de archivos de un peer acepte un trozo
/// antes de darlo por colgado (ver [`Routing::send_bulk`]). Uno vivo libera
/// un lugar cada vez que sale un trozo de 128 KiB — como mucho un par de
/// segundos aun con red muy lenta —, así que medio minuto sin aceptar
/// ninguno no es lentitud.
const BULK_STALL_TIMEOUT: Duration = Duration::from_secs(30);

#[cfg(test)]
mod tests {
    use ionconnect_protocol::{Heartbeat, Message};

    use super::*;

    #[test]
    fn send_to_unknown_device_returns_false() {
        let routing = Routing::new();
        assert!(!routing.send_to(
            DeviceId::new(),
            Message::Heartbeat(Heartbeat { sequence: 0 })
        ));
    }

    #[test]
    fn send_to_registered_device_delivers_the_message() {
        let routing = Routing::new();
        let device = DeviceId::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        routing.register(device, tx);

        assert!(routing.send_to(device, Message::Heartbeat(Heartbeat { sequence: 7 })));
        assert_eq!(
            rx.try_recv(),
            Ok(Message::Heartbeat(Heartbeat { sequence: 7 }))
        );
    }

    #[test]
    fn unregister_stops_delivery() {
        let routing = Routing::new();
        let device = DeviceId::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        routing.register(device, tx);
        routing.unregister(device);

        assert!(!routing.send_to(device, Message::Heartbeat(Heartbeat { sequence: 1 })));
    }

    #[test]
    fn broadcast_reaches_every_registered_device() {
        let routing = Routing::new();
        let (tx_a, mut rx_a) = tokio::sync::mpsc::unbounded_channel();
        let (tx_b, mut rx_b) = tokio::sync::mpsc::unbounded_channel();
        routing.register(DeviceId::new(), tx_a);
        routing.register(DeviceId::new(), tx_b);

        routing.broadcast(&Message::Heartbeat(Heartbeat { sequence: 3 }));

        assert_eq!(
            rx_a.try_recv(),
            Ok(Message::Heartbeat(Heartbeat { sequence: 3 }))
        );
        assert_eq!(
            rx_b.try_recv(),
            Ok(Message::Heartbeat(Heartbeat { sequence: 3 }))
        );
    }

    /// Los trozos de archivo van por la cola bulk, no por la de control: es
    /// lo que deja que una tecla se adelante a una transferencia.
    #[tokio::test]
    async fn send_bulk_uses_the_bulk_queue_and_not_the_control_one() {
        let routing = Routing::new();
        let device = DeviceId::new();
        let (control_tx, mut control_rx) = tokio::sync::mpsc::unbounded_channel();
        let (bulk_tx, mut bulk_rx) = tokio::sync::mpsc::channel(1);
        routing.register(device, control_tx);
        routing.register_bulk(device, bulk_tx);

        assert!(
            routing
                .send_bulk(device, Message::Heartbeat(Heartbeat { sequence: 7 }))
                .await
        );

        assert_eq!(
            bulk_rx.try_recv(),
            Ok(Message::Heartbeat(Heartbeat { sequence: 7 }))
        );
        assert!(control_rx.try_recv().is_err());
    }

    /// La cola bulk es acotada: con ella llena, `send_bulk` espera en vez de
    /// acumular — la contrapresión que frena la lectura del archivo.
    #[tokio::test]
    async fn send_bulk_waits_while_the_bulk_queue_is_full() {
        let routing = std::sync::Arc::new(Routing::new());
        let device = DeviceId::new();
        let (control_tx, _control_rx) = tokio::sync::mpsc::unbounded_channel();
        let (bulk_tx, mut bulk_rx) = tokio::sync::mpsc::channel(1);
        routing.register(device, control_tx);
        routing.register_bulk(device, bulk_tx);
        assert!(
            routing
                .send_bulk(device, Message::Heartbeat(Heartbeat { sequence: 1 }))
                .await
        );

        let pending = tokio::spawn({
            let routing = routing.clone();
            async move {
                routing
                    .send_bulk(device, Message::Heartbeat(Heartbeat { sequence: 2 }))
                    .await
            }
        });
        tokio::task::yield_now().await;
        assert!(
            !pending.is_finished(),
            "con la cola llena tiene que esperar"
        );

        assert!(bulk_rx.recv().await.is_some());
        assert!(pending.await.expect("la tarea no debería fallar"));
    }

    #[tokio::test]
    async fn send_bulk_falls_back_to_control_without_a_bulk_queue() {
        let routing = Routing::new();
        let device = DeviceId::new();
        let (control_tx, mut control_rx) = tokio::sync::mpsc::unbounded_channel();
        routing.register(device, control_tx);

        assert!(
            routing
                .send_bulk(device, Message::Heartbeat(Heartbeat { sequence: 9 }))
                .await
        );

        assert_eq!(
            control_rx.try_recv(),
            Ok(Message::Heartbeat(Heartbeat { sequence: 9 }))
        );
    }

    /// Un peer colgado (su cola no se vacía) se saca del envío después del
    /// plazo, y los demás siguen recibiendo — antes frenaba a todos.
    #[tokio::test]
    async fn broadcast_bulk_drops_a_stalled_peer_and_keeps_the_others() {
        let routing = Routing::new();
        let stalled = DeviceId::new();
        let alive = DeviceId::new();
        let (stalled_control, _stalled_control_rx) = tokio::sync::mpsc::unbounded_channel();
        let (alive_control, _alive_control_rx) = tokio::sync::mpsc::unbounded_channel();
        // Capacidad 1 y nadie la vacía: el primer mensaje entra, el segundo
        // ya no tiene lugar.
        let (stalled_bulk, _stalled_bulk_rx) = tokio::sync::mpsc::channel(1);
        let (alive_bulk, mut alive_bulk_rx) = tokio::sync::mpsc::channel(8);
        routing.register(stalled, stalled_control);
        routing.register(alive, alive_control);
        routing.register_bulk(stalled, stalled_bulk);
        routing.register_bulk(alive, alive_bulk);
        let patience = Duration::from_millis(20);
        let mut peers = vec![stalled, alive];

        for sequence in 0..3 {
            routing
                .broadcast_bulk_within(
                    &mut peers,
                    &Message::Heartbeat(Heartbeat { sequence }),
                    patience,
                )
                .await;
        }

        assert_eq!(peers, vec![alive]);
        for sequence in 0..3 {
            assert_eq!(
                alive_bulk_rx.try_recv(),
                Ok(Message::Heartbeat(Heartbeat { sequence }))
            );
        }
    }

    #[tokio::test]
    async fn broadcast_bulk_drops_a_peer_that_disconnected() {
        let routing = Routing::new();
        let gone = DeviceId::new();
        let mut peers = vec![gone];

        routing
            .broadcast_bulk(&mut peers, &Message::Heartbeat(Heartbeat { sequence: 0 }))
            .await;

        assert!(peers.is_empty());
    }
}
