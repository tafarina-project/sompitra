#!/bin/sh
# Premier et seul programme de la machine d'essai : le disque, le réseau, puis le service.
busybox mount -t proc proc /proc
busybox mount -t sysfs sys /sys
busybox mount -t devtmpfs dev /dev
while read -r module; do busybox insmod "$module"; done < /modules/ordre
busybox ip link set lo up
busybox ip link set eth0 up
busybox ip addr add 10.0.2.15/24 dev eth0
read -r systeme < /systeme
busybox mount -t "$systeme" /dev/vda /data || echo "MONTAGE REFUSE"
export SOMPITRA_DATA=/data SOMPITRA_ACCESS_KEY=essai SOMPITRA_MAX_OBJECT_MB=5
export SOMPITRA_SECRET_KEY=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
if [ -d /data/objects ]; then /sompitra verify; echo "VERIFY $?"; fi
/sompitra > /dev/null
echo "SERVICE ARRETE $?"
busybox sleep 1000
