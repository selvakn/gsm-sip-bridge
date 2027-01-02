# gsm-sip-bridge — one image, two optional subsystems:
#   1. the circuit-switched GSM-to-SIP daemon (always attempted; no-ops
#      gracefully if no supported modem is attached)
#   2. the inbound VoWiFi-to-SIP bridge (specs/011-vowifi-sip-bridge) — an
#      ePDG tunnel + vowifi-ims-agent/vowifi-sip-agent, gated on
#      [vowifi].enabled in the mounted config.toml. Two tunnel engines exist
#      (specs/012-strongswan-epdg), selected at deploy time by
#      [vowifi].tunnel_engine: strongSwan ("strongswan", the default — proper
#      IKE rekeying/re-auth/DPD/MOBIKE and a network namespace that survives
#      reconnects, via a pcscd/vpcd bridge to the SIM inside the modem), or the
#      original SWu-IKEv2 Python dialer ("swu"). Only strongSwan ships in the
#      default *slim* image; the "swu" engine's Python payload is an opt-in
#      build (ARG INCLUDE_SWU=true → the on-demand `-swu` full image), see
#      specs/033-slim-optional-swu-image and the ARG below.
#
# docker/entrypoint.sh decides at container start which of these to launch,
# by asking the binary itself (`gsm-sip-bridge config vowifi-enabled`)
# rather than hand-parsing TOML in bash.
#
# Alpine/musl throughout (not Debian/glibc): the only reason this was ever
# Debian was to build pyscard in the same stage it shipped in. Splitting the
# Python build into its own stage removes that constraint, and Alpine's
# apk repos carry every native dependency this image needs — PJSIP's own
# build deps, the AMR-NB/AMR-WB codec libs, and pcsclite for pyscard — so
# there's no reason to carry glibc's and Debian's much larger base + apt
# footprint. See docker/patches/ for the one carrier/modem-specific patch
# applied to the vendored SWu-IKEv2 dialer.
ARG PJSIP_VERSION=2.17
ARG ALPINE_VERSION=3.24
# specs/033-slim-optional-swu-image: the SWu/Python tunnel engine is an opt-in
# build-time payload. Default false → the slim image (strongSwan only). Set
# --build-arg INCLUDE_SWU=true for the on-demand full image (published under a
# `-swu` tag). Global scope so it can be interpolated in the `FROM
# swu-${INCLUDE_SWU}` selector below; re-declared inside the runtime stage to
# gate python3.
ARG INCLUDE_SWU=false

# Stage 1: build PJSIP as static libraries.
#
# Only PJSIP itself ends up statically linked (--disable-shared below; its
# configure has no --enable-static, static archives are always built); OpenSSL,
# ALSA, libuuid, and libudev stay ordinary dynamic Alpine runtime packages —
# see pjsua-sys/build.rs's `system_libs` set, which force-dynamic-links exactly
# those even when PJSUA_SYS_STATIC=1.
FROM alpine:${ALPINE_VERSION} AS pjsip-builder
ARG PJSIP_VERSION
RUN apk add --no-cache \
        build-base wget pkgconf \
        openssl-dev alsa-lib-dev util-linux-dev linux-headers \
        opencore-amr-dev vo-amrwbenc-dev opus-dev

# Issue #109 / spec 085: AMR-WB, AMR-NB and Opus on the phone-facing leg need
# the codecs compiled into PJSIP. configure autodetects them but fails
# *silently* when a -dev package is missing, so the --with-* flags below are
# explicit and the config_auto.h check fails the image build instead of
# producing a PJSIP that only lacks the codecs at runtime.

# PJSIP's build-time config: enables L16/16000, which the VoWiFi bridge's
# wideband path needs and which pjproject does not register by default.
COPY docker/pjsip-config-site.h /tmp/config_site.h

RUN wget -q "https://github.com/pjsip/pjproject/archive/refs/tags/${PJSIP_VERSION}.tar.gz" && \
    tar xzf "${PJSIP_VERSION}.tar.gz" && \
    cd "pjproject-${PJSIP_VERSION}" && \
    cp /tmp/config_site.h pjlib/include/pj/config_site.h && \
    ./configure --prefix=/usr/local --disable-shared \
        --disable-video --disable-v4l2 --with-external-pa=no \
        --with-opencore-amr=/usr --with-opencore-amrwbenc=/usr --with-opus=/usr \
        CFLAGS="-fPIC" && \
    for m in PJMEDIA_HAS_OPENCORE_AMRNB_CODEC PJMEDIA_HAS_OPENCORE_AMRWB_CODEC PJMEDIA_HAS_OPUS_CODEC; do \
        grep -Eq "#define ${m}[[:space:]]+1" pjmedia/include/pjmedia-codec/config_auto.h \
            || { echo "pjproject configure did not enable ${m}" >&2; exit 1; }; \
    done && \
    make -j"$(nproc)" dep && make -j"$(nproc)" && make install

# Stage 2: build gsm-sip-bridge against the static PJSIP from stage 1.
FROM rust:1-alpine${ALPINE_VERSION} AS rust-builder
RUN apk add --no-cache \
        build-base pkgconf clang-dev \
        openssl-dev alsa-lib-dev util-linux-dev eudev-dev linux-headers \
        opencore-amr-dev vo-amrwbenc-dev opus-dev pcsc-lite-dev
COPY --from=pjsip-builder /usr/local /usr/local

WORKDIR /app
COPY Cargo.toml Cargo.lock rust-toolchain.toml deny.toml ./
COPY pjsua-sys/ pjsua-sys/
COPY pjsua-safe/ pjsua-safe/
COPY amr-sys/ amr-sys/
COPY amr-safe/ amr-safe/
COPY siptest/ siptest/
COPY gsm-sip-bridge/ gsm-sip-bridge/

ENV PKG_CONFIG_PATH="/usr/local/lib/pkgconfig"
ENV PJSUA_SYS_STATIC="1"
# musl's default Rust target statically links the whole binary, including
# libc — which would prevent the dynamic libs above (ssl, asound, uuid,
# udev) from resolving at link/run time. -crt-static off keeps those dynamic,
# matching how the previous Debian/glibc build linked them.
ENV RUSTFLAGS="-C target-feature=-crt-static"
RUN cargo build --release -p gsm-sip-bridge --bin gsm-sip-bridge \
    --features gsm-sip-bridge/pjsip-linked,gsm-sip-bridge/amr-linked

# Stage 3: build the SWu-IKEv2 Python dialer's dependencies (pyscard et al)
# in isolation, so the compiler toolchain that only exists to build them
# (build-base, swig, python3-dev, pcsc-lite-dev) never reaches the runtime
# image. `pip install --target` (not a venv) so the result is a plain
# directory tree that COPYs cleanly into the runtime stage without needing
# a matching venv interpreter symlink there.
FROM alpine:${ALPINE_VERSION} AS python-builder
RUN apk add --no-cache \
        python3 py3-pip python3-dev \
        build-base swig pcsc-lite-dev \
        git

# Vendor the SWu-IKEv2 dialer and the mitshell 'card' module. Per the
# osmocom wiki the 'card' package must be copied in as a local module — do
# NOT `pip install card` (that pulls an unrelated PyPI package).
WORKDIR /opt
RUN git clone --depth 1 https://github.com/fasferraz/SWu-IKEv2.git \
    && git clone --depth 1 https://github.com/mitshell/card.git \
    && cp -av card/card SWu-IKEv2/card

# Fixes needed for the Quectel EC200U / Vodafone India USIM — see the patch
# file for details (P2 byte + AT+CSIM response-chaining quirks).
# Upstream stores swu_emulator.py with CRLF line endings; our patch's context
# uses LF, so normalize before applying (patch --binary matches EOLs exactly).
COPY docker/patches/0001-ec200u-at-csim-fixes.patch /tmp/
RUN sed -i 's/\r$//' SWu-IKEv2/swu_emulator.py \
    && patch --binary -p1 -d SWu-IKEv2 < /tmp/0001-ec200u-at-csim-fixes.patch \
    && rm /tmp/0001-ec200u-at-csim-fixes.patch

# Python deps. Use pyserial (NOT the 'serial' PyPI pkg) to provide `import serial`.
RUN pip install --root-user-action=ignore --no-cache-dir --target=/opt/pydeps \
        wheel pyserial requests cryptography pycryptodome pyscard \
    && pip install --root-user-action=ignore --no-cache-dir --target=/opt/pydeps \
        git+https://github.com/mitshell/CryptoMobile.git

# Stage 4: assemble the SWu/Python payload the runtime stage COPYs, selected by
# ARG INCLUDE_SWU (specs/033-slim-optional-swu-image). Two candidate stages,
# one alias:
#   swu-false — an empty /swu-root, no marker (the slim default)
#   swu-true  — the real payload (dialer + pydeps) plus the swu-available
#               marker the running binary checks to fail fast when a slim image
#               is asked to run the `swu` engine
# BuildKit only builds stages reachable from the final target, so a default
# (slim) build never builds `python-builder`/`swu-true` — the ~72 MB Python
# interpreter, deps, and dialer are never produced.
FROM alpine:${ALPINE_VERSION} AS swu-false
RUN mkdir -p /swu-root

FROM python-builder AS swu-true
RUN mkdir -p /swu-root/opt /swu-root/etc/gsm-sip-bridge \
    && cp -a /opt/SWu-IKEv2 /swu-root/opt/SWu-IKEv2 \
    && cp -a /opt/pydeps    /swu-root/opt/pydeps \
    && touch /swu-root/etc/gsm-sip-bridge/swu-available

FROM swu-${INCLUDE_SWU} AS swu-payload

# Stage 5: build strongSwan (specs/012-strongswan-epdg) — the osmocom
# "strongswan-epdg" fork, which adds two things upstream strongSwan lacks
# and this feature needs: the P-CSCF config-attribute request (`p-cscf`
# plugin) and USIM/AKA authentication via a PC/SC card (`eap-sim-pcsc`
# patched for real USIM auth, not just test vectors). Pinned to a specific
# `jolly/work` commit (not floating on the branch) — validated to build
# clean on Alpine/musl at this commit; research.md item 8's "does the fork
# build on musl" risk is resolved: yes, with one extra package (`gperf`)
# beyond what research.md anticipated.
FROM alpine:${ALPINE_VERSION} AS strongswan-builder
RUN apk add --no-cache \
        build-base autoconf automake libtool pkgconf gettext-dev \
        openssl-dev pcsc-lite-dev linux-headers git bison flex gperf

WORKDIR /build
RUN git clone https://gitea.osmocom.org/ims-volte-vowifi/strongswan-epdg.git \
    && git -C strongswan-epdg checkout 022f3e515b2c7b607def0fbbf1d7b9b1df08fb8c
WORKDIR /build/strongswan-epdg

# Adds a vici `dpd` command and `swanctl --dpd --ike <name>`: queue one
# ordinary IKEv2 liveness check on an established IKE_SA, on demand. The
# underlay guard (specs/100-vowifi-underlay-guard, FR-004a, research R5) sends
# one before it tears down a tunnel on an inference of "the ePDG is gone", so
# it can tell a carrier fault from an uplink outage without waiting up to
# ~285s for charon's own DPD. Stock strongSwan 5.9 has no way to ask for one.
COPY docker/patches/0002-strongswan-vici-dpd.patch /tmp/
RUN patch -p1 < /tmp/0002-strongswan-vici-dpd.patch

# gettext 1.0 (Alpine 3.24) keeps its m4 macros (AC_LIB_PREFIX, ...) in
# /usr/share/gettext/m4 instead of /usr/share/aclocal, so autoreconf has to be
# pointed there or configure.ac fails with "undefined or overquoted macro".
RUN autoreconf -if -I /usr/share/gettext/m4
# --disable-defaults: only the plugins this feature actually uses get
# built — smaller image, smaller attack surface, and avoids dragging in
# build deps (e.g. gmp, curl, ldap) for crypto backends/features we don't
# need (--enable-openssl covers IKE crypto and DH on its own).
# -std=gnu17: GCC 15 (Alpine 3.24) defaults to C23, where an empty parameter
# list means (void), so strongSwan's `bool return_false();` no longer matches
# its `bool (*)(void *)` callback type and the build stops with
# -Wincompatible-pointer-types. This code base is C11/gnu17 throughout.
RUN ./configure --prefix=/usr --sysconfdir=/etc \
        --disable-defaults \
        --enable-charon --enable-ikev2 --enable-swanctl --enable-vici \
        --enable-eap-aka --enable-eap-sim --enable-eap-sim-pcsc \
        --enable-eap-identity --enable-p-cscf --enable-openssl \
        --enable-random --enable-nonce --enable-hmac \
        --enable-socket-default --enable-kernel-netlink --enable-resolve \
        --enable-updown --enable-stroke \
        CFLAGS="-fPIC -std=gnu17"
RUN make -j"$(nproc)"
RUN make install DESTDIR=/staging

# Stage 6: build vpcd (specs/012-strongswan-epdg) — vsmartcard's virtual
# PC/SC reader, the pcscd-side driver that `eap-sim-pcsc` (above) talks to
# and that `vowifi-usim-bridge` (gsm-sip-bridge itself) connects to as a
# TCP client, forwarding APDUs to the SIM inside the modem over AT+CSIM.
# Only the `vpcd`/`ifd-vpcd` subprojects are built — not `vicc`/`vpicc`
# (interactive client-side testing tools, not needed at runtime).
# Pinned to a specific master commit for reproducibility.
FROM alpine:${ALPINE_VERSION} AS vpcd-builder
RUN apk add --no-cache \
        build-base autoconf automake libtool pkgconf git \
        pcsc-lite-dev python3 help2man

WORKDIR /build
RUN git clone https://github.com/frankmorgner/vsmartcard.git \
    && git -C vsmartcard checkout 809675dc982addfc3fdb8cbaf177e4430477b0b2
WORKDIR /build/vsmartcard/virtualsmartcard

RUN autoreconf -vis
# Explicit serialdropdir/serialconfdir: the configure-computed defaults
# double up the prefix with pkg-config's already-absolute usbdropdir
# (producing /usr/usr/...) — verified while proving this stage; pin the
# correct absolute paths instead.
#
# --enable-vpcdslots=8 (default is 2): multi-card VoWiFi
# (specs/013-multi-card-vowifi) runs ONE pcscd exposing one vpcd reader with
# N slots — vpcd opens one listening socket per slot on incrementing ports
# (35963, 35964, ...), one per VoWiFi line. This is vpcd's own intended
# multi-card mode (`ctx[slot]` is per-slot, no shared global state to
# collide), and it's what lets a single pcscd serve every line: charon's
# eap-sim-pcsc plugin scans all slots and selects each line's SIM by IMSI
# (`strstr(full_nai, imsi)` in eap_sim_pcsc_card.c — it is explicitly built
# to disambiguate multiple readers this way). 8 matches [vowifi].max_lines'
# default; raising max_lines beyond 8 needs a matching bump here.
RUN ./configure --prefix=/usr \
        --enable-serialdropdir=/usr/lib/pcsc/drivers/serial \
        --enable-serialconfdir=/etc/reader.conf.d \
        --enable-vpcdslots=8
RUN make -j"$(nproc)" -C src/vpcd
RUN make -j"$(nproc)" -C src/ifd-vpcd
RUN make -C src/vpcd install DESTDIR=/staging
RUN make -C src/ifd-vpcd install DESTDIR=/staging

# Stage 7: runtime image — gsm-sip-bridge (stage 2), the SWu-IKEv2 Python
# dialer (stage 3), and the strongSwan/vpcd engine (stages 5-6), on plain
# Alpine with only the shared libs all of them need. Both ePDG tunnel
# engines ship in the one image, selectable at deploy time via
# [vowifi].tunnel_engine in config.toml (specs/012-strongswan-epdg) — the
# legacy SWu engine stays until strongSwan is proven against both carriers
# (spec FR-001/FR-009).
FROM alpine:${ALPINE_VERSION}

# specs/033: re-declared here (global ARGs don't cross into a stage) to gate the
# python3 runtime package on the full-image build.
ARG INCLUDE_SWU=false

# bash: docker/entrypoint.sh is now a 28-line precondition-check-and-exec
#   shim, but the SWu-IKEv2 dialer's own scripts still expect bash.
# python3 -> only in the full (-swu) image (specs/033): installed by the
#   conditional RUN below, not this list. Must match python-builder's python3
#   (same ALPINE_VERSION base) for the compiled pyscard/cryptography extensions
#   copied in below to load.
# iproute2 -> `ip`, shelled out to by `supervise` for the vowifi bridge's veth
#   pair; the SWu dialer also uses it. (net-tools moved to the full-image
#   conditional above — specs/033. What actually needs it is the SWu dialer's
#   `/sbin/ifconfig` call, which parses net-tools' output format; net-tools
#   overwrites busybox's `/sbin/ifconfig` symlink with the real binary. Its
#   `route add` calls resolve to busybox `/sbin/route` regardless, since
#   net-tools ships `route` at `/bin/route`, which loses to `/sbin` in PATH.)
# iputils/procps -> `supervise`'s keepalive + pgrep. (The ePDG DNS lookup no
#   longer shells out to bind-tools' `dig`; it resolves in-process — specs/033.
#   Alpine's base busybox still provides `dig`-less applets like `nslookup`,
#   `wget`, and `route`, but nothing at runtime depends on those.)
# alsa-lib/libssl3/libcrypto3/libuuid/eudev-libs/libgcc -> runtime shared libs
#   for the gsm-sip-bridge binary (PJSIP itself is statically linked; these
#   are its dynamic dependencies — eudev-libs via the `serialport` crate,
#   the rest per pjsua-sys/build.rs's `system_libs` set)
# opencore-amr/vo-amrwbenc -> AMR encode/decode runtime libs (amr-linked is
#   enabled in the build above). Needed in both directions: an *outbound*
#   offer that doesn't list AMR-WB is rejected even when the network then
#   negotiates PCMU (commit 830ac87), and an *inbound* carrier offer
#   frequently carries no PCMU at all — Airtel offers AMR-WB + AMR-NB on some
#   mobile-terminating calls and AMR-NB alone on others, so without both
#   codecs those calls can only be declined.
#   They (plus opus) also serve PJSIP's phone-facing leg (spec 085, #109):
#   the PJSIP build links them dynamically (pjsua-sys/build.rs system_libs).
# pcsc-lite-libs -> pyscard's runtime dependency (libpcsclite.so); also
#   charon's eap-sim-pcsc plugin and the vpcd driver (both stage 5/6
#   outputs, dynamically linked against it — confirmed via ldd while
#   proving those stages)
# pcsc-lite -> the pcscd daemon itself (specs/012-strongswan-epdg): bridges
#   charon's eap-sim-pcsc plugin to the vpcd virtual reader (stage 6)
# ccid -> generic USB CCID PC/SC driver (specs/023-omnikey-pcsc-vowifi):
#   lets pcscd see a *real* USB smart-card reader (e.g. OmniKey AG 3x21),
#   self-registering via USB hotplug — unlike vpcd it needs no static
#   reader.conf.d entry. Coexists with vpcd; eap-sim-pcsc auto-detects
#   whatever reader(s) pcscd exposes, real or virtual.
RUN apk add --no-cache \
        bash \
        iproute2 iputils procps \
        alsa-lib libssl3 libcrypto3 libuuid eudev-libs libgcc \
        opencore-amr vo-amrwbenc opus \
        pcsc-lite-libs pcsc-lite ccid \
        ca-certificates

# specs/033: python3 and net-tools ship only in the full (-swu) image. The slim
# default has no Python interpreter at all (the SWu payload COPYed below is
# empty there). net-tools is needed only by the SWu dialer's `/sbin/ifconfig`
# call, whose net-tools output format the dialer parses — installing net-tools
# overwrites busybox's `/sbin/ifconfig` symlink with the real binary (its
# `route` never wins over busybox `/sbin/route` in PATH, so `route` isn't the
# reason). supervise and the strongSwan path use only iproute2's `ip`.
#
# The bind-tools and wget *packages* are dropped from both variants: the ePDG
# DNS lookup now resolves in-process (supervise::orchestrate::resolve_epdg_ip)
# so `dig` is genuinely gone, and nothing at runtime invokes wget. Note the
# Alpine base's busybox still provides `wget`/`route`/`ifconfig` applets — this
# removes the standalone packages, not those applets.
RUN if [ "$INCLUDE_SWU" = "true" ]; then apk add --no-cache python3 net-tools; fi

RUN addgroup -S bridge && adduser -S -G bridge -h /data bridge

# specs/033: the SWu/Python payload — the dialer, pydeps, and the
# `swu-available` marker in the full image; an empty tree in the slim default.
# Selected by ARG INCLUDE_SWU via the swu-payload stage alias above. PYTHONPATH
# is harmless when /opt/pydeps is absent.
COPY --from=swu-payload /swu-root/ /
ENV PYTHONPATH="/opt/pydeps"

COPY --from=rust-builder /app/target/release/gsm-sip-bridge /usr/local/bin/gsm-sip-bridge
COPY etc/99-ec20-gsm-sip-bridge.rules /etc/udev/rules.d/

# strongSwan (specs/012-strongswan-epdg): charon + swanctl + the plugins
# built in stage 5, plus the vpcd virtual-reader driver from stage 6 and
# its pcscd reader.conf.d entry. Copied selectively (not the whole
# /staging tree) — man pages, headers, and the legacy `ipsec`/starter CLI
# aren't needed at runtime; charon/swanctl are driven via swanctl.conf and
# this project's own entrypoint.sh, not the ipsec.conf/starter workflow.
COPY --from=strongswan-builder /staging/usr/libexec/ipsec/charon /usr/libexec/ipsec/charon
COPY --from=strongswan-builder /staging/usr/sbin/swanctl /usr/sbin/swanctl
COPY --from=strongswan-builder /staging/usr/lib/ipsec /usr/lib/ipsec
COPY --from=strongswan-builder /staging/etc/strongswan.conf /etc/strongswan.conf
COPY --from=strongswan-builder /staging/etc/strongswan.d /etc/strongswan.d
COPY --from=vpcd-builder /staging/usr/lib/pcsc/drivers/serial /usr/lib/pcsc/drivers/serial
COPY --from=vpcd-builder /staging/etc/reader.conf.d/vpcd /etc/reader.conf.d/vpcd

# This project's own strongSwan config overrides (specs/012-strongswan-epdg,
# docker/strongswan/): p-cscf's `enable { ims = yes }` block, resolve's
# scratch-file redirect, and the extra reliability settings, replacing/adding
# to the fork's empty-by-default
# strongswan.d templates. swanctl-epdg.conf.template is rendered by
# entrypoint.sh at runtime (needs the SIM's IMSI), not baked in here.
COPY docker/strongswan/charon-logging.conf /etc/strongswan.d/charon-logging.conf
COPY docker/strongswan/charon-extra.conf /etc/strongswan.d/charon-extra.conf
COPY docker/strongswan/p-cscf.conf /etc/strongswan.d/charon/p-cscf.conf
# Overwrites the fork's 0-byte placeholder. Without it the `resolve` plugin
# writes the carrier's IMS DNS servers into /etc/resolv.conf on every tunnel
# establishment, breaking every outbound HTTPS call the daemon makes (Discord
# alerts, SMS forwarding) — see the file itself for the live diagnosis.
COPY docker/strongswan/resolve.conf /etc/strongswan.d/charon/resolve.conf
COPY docker/strongswan/ims.updown /etc/strongswan.d/ims.updown
COPY docker/strongswan/swanctl-epdg.conf.template /etc/strongswan.d/swanctl-epdg.conf.template
COPY docker/strongswan/swanctl.conf /etc/swanctl/swanctl.conf
RUN chmod +x /etc/strongswan.d/ims.updown \
    && mkdir -p /etc/swanctl/conf.d

RUN mkdir -p /data /etc/gsm-sip-bridge && chown bridge:bridge /data
VOLUME ["/data"]

COPY docker/entrypoint.sh /usr/local/bin/entrypoint.sh
RUN chmod +x /usr/local/bin/entrypoint.sh

# Runs as root (not `bridge`): the VoWiFi tunnel subsystem needs
# CAP_NET_ADMIN/CAP_SYS_ADMIN for netns/veth/tun management, granted via
# `privileged: true` in docker-compose.yml — capabilities are only usable
# by a process that's actually root inside the container. Matches this
# image's behavior before this change too (the old entrypoint execed
# gsm-sip-bridge directly with no privilege drop).
#
# specs/033: this WORKDIR is the cwd the SWu dialer's `python3 swu_emulator.py`
# is spawned relative to, so it stays unconditional. On the slim image (no SWu
# payload) it just creates an empty /opt/SWu-IKEv2 and the container cwd points
# there harmlessly — the strongSwan path never depends on cwd, and the swu-on-
# slim guard in `run` has already exited before anything would use it.
WORKDIR /opt/SWu-IKEv2

# The probe is a subcommand of the binary itself, not a script: its per-line
# checks go through the same tested `supervise::runner::CommandRunner` seam as
# the rest of orchestration (see `commands::healthcheck`). This is what
# removed the last `eval`-a-shell-env-dump coupling from the image.
# `start-period` is sized for how long a *carrier* takes, not how long this
# process takes to boot. A line is only healthy once its ePDG tunnel is up and
# has been assigned a P-CSCF, which means IKE_SA_INIT, EAP-AKA against the SIM,
# CHILD_SA, and the address landing on the XFRM interface — all at the far end
# of somebody else's network. Measured 2026-07-29 on two lines: tunnels up in
# 30-60s, and one line churned (interface recreated, SA renegotiated) for
# roughly two minutes before settling.
#
# At the old 15s the container went `unhealthy` after 15 + 3x30 = 105s, i.e.
# before a perfectly normal startup had finished. Widening this costs nothing
# when things are fine — `start-period` only defers the *unhealthy* verdict,
# and the container still reports healthy the moment the first check passes.
HEALTHCHECK --interval=30s --timeout=5s --start-period=180s --retries=3 \
    CMD ["/usr/local/bin/gsm-sip-bridge", "--config", "/etc/gsm-sip-bridge/config.toml", "healthcheck"]

ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
