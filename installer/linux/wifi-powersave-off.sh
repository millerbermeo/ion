#!/bin/sh
# Desactiva el ahorro de energía del Wi-Fi para que IonConnect no tenga lag.
#
# Con el ahorro activado la tarjeta duerme entre beacons del router (~100 ms)
# y retiene los paquetes que le llegan hasta despertar: medido en LAN, el RTT
# hacia un cliente con power save pasó de <5 ms a 62 ms de promedio con picos
# de 205 ms. El `MouseMove` va justamente del servidor al cliente, así que el
# cursor remoto avanza a saltos.
#
# Uso (como root): wifi-powersave-off.sh [apply|remove]
# Para conservar el ahorro (p. ej. una laptop que prioriza batería), correr
# `install.sh` con IONCONNECT_KEEP_WIFI_POWERSAVE=1.
#   apply  (por defecto) deja la config persistente en NetworkManager y lo
#          apaga ya en las interfaces Wi-Fi actuales, sin cortar la conexión.
#   remove borra la config persistente (lo usa la desinstalación del .deb).
#
# Lo usan `install.sh` y el post-install del paquete .deb. POSIX sh a
# propósito: dpkg corre los scripts de mantenimiento con /bin/sh.
set -u

CONF_DIR=/etc/NetworkManager/conf.d
CONF_FILE="$CONF_DIR/90-ionconnect-wifi-powersave-off.conf"

remove() {
  rm -f "$CONF_FILE"
}

apply() {
  # Persistente: NetworkManager la aplica cada vez que activa una conexión
  # Wi-Fi (2 = desactivado). Sin NetworkManager no hay dónde dejarla.
  if [ -d "$CONF_DIR" ]; then
    cat > "$CONF_FILE" <<'EOF'
# Instalado por IonConnect: el ahorro de energía del Wi-Fi mete 50-200 ms de
# lag al mouse/teclado compartido. Borrá este archivo para volver al default.
[connection]
wifi.powersave = 2
EOF
  fi

  # Inmediato, en las interfaces que ya están conectadas: la config de
  # NetworkManager recién se aplica al reconectar, y reiniciarlo durante la
  # instalación cortaría la red.
  for dev in /sys/class/net/*; do
    [ -d "$dev/wireless" ] || [ -d "$dev/phy80211" ] || continue
    iface=$(basename "$dev")
    if command -v iw >/dev/null 2>&1; then
      iw dev "$iface" set power_save off 2>/dev/null || true
    elif command -v iwconfig >/dev/null 2>&1; then
      iwconfig "$iface" power off 2>/dev/null || true
    fi
  done
}

# Además de apply/remove entiende los argumentos con que dpkg llama a los
# scripts de mantenimiento, así el mismo archivo es el postinst y el postrm
# del .deb (`gui/src-tauri/tauri.conf.json`): postinst recibe `configure`;
# postrm recibe `remove`/`purge` al desinstalar y `upgrade` al actualizar
# (ahí no hay que borrar nada, el postinst de la versión nueva lo reescribe).
case "${1:-apply}" in
  apply | configure) apply ;;
  remove | purge) remove ;;
  upgrade | failed-upgrade | abort-install | abort-upgrade | abort-remove | abort-deconfigure | disappear) ;;
  *) echo "uso: $0 [apply|remove]" >&2; exit 2 ;;
esac
exit 0
