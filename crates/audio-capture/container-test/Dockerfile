# Arch: the PC's distribution, with the same PipeWire
FROM archlinux:latest
RUN pacman -Syu --noconfirm --needed pipewire pipewire-audio pipewire-pulse wireplumber libpulse python && pacman -Scc --noconfirm
RUN useradd -m tester
