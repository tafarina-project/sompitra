# Machine d'essai des coupures de courant : QEMU, le noyau d'Alpine et de quoi formater un disque.
FROM docker.io/library/alpine:3.23@sha256:644c1ad8fc45cc581ab1b5ea7ec1bebc9b037fd4801ad697ca124deb3f9c9332
RUN apk add --no-cache busybox-static e2fsprogs kmod linux-virt python3 qemu-system-x86_64 xfsprogs
COPY client.py coupure/disque.py coupure/coupure.py coupure/demarrer.sh /essai/
ENTRYPOINT ["python3", "/essai/coupure.py"]
