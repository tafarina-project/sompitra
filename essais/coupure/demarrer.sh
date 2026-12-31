#!/bin/sh
# Premier et seul programme de la machine d'essai : le disque, le réseau, puis le service.
echo "ETAPE noyau demarre"
busybox mount -t proc proc /proc
busybox mount -t sysfs sys /sys
busybox mount -t devtmpfs dev /dev
# Où en est le démarrage, en secondes depuis l'allumage : la dernière étape affichée situe un blocage.
etape() { echo "ETAPE $(busybox cut -d ' ' -f 1 /proc/uptime) s : $1"; }
export SOMPITRA_DATA=/data SOMPITRA_ACCESS_KEY=essai SOMPITRA_MAX_OBJECT_MB=5
export SOMPITRA_SECRET_KEY=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
# Une machine qui vit encore après 60 secondes ne répond pas : dire pourquoi. Lancé avant le disque et la
# vérification, qui peuvent bloquer eux aussi.
(
    busybox sleep 60
    echo "DIAGNOSTIC $(busybox date)"
    busybox ps
    busybox netstat -tan
    busybox ip addr
    busybox ip neigh
    /sompitra health; echo "HEALTH $?"
    echo 8 > /proc/sys/kernel/printk
    echo w > /proc/sysrq-trigger
) &
etape "modules"
while read -r module; do busybox insmod "$module"; done < /modules/ordre
busybox ip link set lo up
busybox ip link set eth0 up
busybox ip addr add 10.0.2.15/24 dev eth0
read -r systeme < /systeme
etape "montage du disque"
busybox mount -t "$systeme" /dev/vda /data || echo "MONTAGE REFUSE"
etape "verification des objets"
if [ -d /data/objects ]; then /sompitra verify; echo "VERIFY $?"; fi
# Le service vu de l'intérieur, sans passer par le réseau de la machine.
(until /sompitra health 2> /dev/null; do busybox sleep 0.2; done; echo "SERVICE PRET") &
etape "service"
/sompitra > /dev/null
echo "SERVICE ARRETE $?"
busybox sleep 1000
