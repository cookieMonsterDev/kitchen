# syntax=docker/dockerfile:1
# Build from the repository root:
#   docker build -f apps/sous-files/Dockerfile -t sous-files .

FROM debian:trixie-20261218-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979 AS debian

FROM debian AS ffmpeg-source
ARG FFMPEG_VERSION=9.1
ARG FFMPEG_SHA256=1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433
RUN apt-get update && apt-get install -y --no-install-recommends \
        gcc libc6-dev make nasm pkg-config xz-utils zlib1g-dev \
        libaom-dev libdav1d-dev libmp3lame-dev libopus-dev libvpx-dev libwebp-dev libx264-dev
ADD --checksum=sha256:${FFMPEG_SHA256} \
    https://ffmpeg.org/releases/ffmpeg-${FFMPEG_VERSION}.tar.xz /ffmpeg.tar.xz

FROM ffmpeg-source AS ffmpeg
WORKDIR /build
# Only what the supported conversions need, so untrusted files reach little parser code.
# Configure does not select by itself: xstack, which joins the tiles of HEIC and AVIF files,
# and lut, which negate needs.
RUN tar -xJf /ffmpeg.tar.xz --strip-components=1 && ./configure \
        --prefix=/opt/ffmpeg \
        --disable-everything --disable-autodetect --disable-network --disable-doc \
        --disable-debug --disable-ffplay --disable-avdevice \
        --enable-gpl --enable-pthreads --enable-zlib \
        --enable-libaom --enable-libdav1d --enable-libmp3lame --enable-libopus \
        --enable-libvpx --enable-libwebp --enable-libx264 \
        --enable-protocol=file,pipe \
        --enable-demuxer=image2,gif \
        --enable-demuxer=mov,matroska,mp3,ogg,flac,wav \
        --enable-muxer=image2,avif,webp,mp4,ipod,webm,hls,mp3,opus,flac,wav,null \
        --enable-decoder=mjpeg,png,webp,gif,h264,hevc,vp8,vp9,libdav1d,mpeg4,prores,dnxhd \
        --enable-decoder=aac,mp3float,opus,vorbis,flac,alac,ac3,eac3 \
        --enable-decoder=pcm_s16le,pcm_s16be,pcm_s24le,pcm_s24be,pcm_s32le,pcm_s32be \
        --enable-decoder=pcm_f32le,pcm_f32be,pcm_f64le,pcm_f64be \
        --enable-decoder=pcm_u8,pcm_s8,pcm_alaw,pcm_mulaw \
        --enable-encoder=mjpeg,png,libwebp,libaom_av1,libx264,libvpx_vp9,wrapped_avframe \
        --enable-encoder=aac,libmp3lame,libopus,flac,pcm_s16le \
        --enable-parser=gif,h264,hevc,vp8,vp9,av1,mpeg4video \
        --enable-parser=aac,mpegaudio,opus,vorbis,flac,ac3 \
        --enable-bsf=h264_mp4toannexb,hevc_mp4toannexb,aac_adtstoasc,vp9_superframe \
        --enable-bsf=vp9_superframe_split,av1_frame_merge,extract_extradata,null \
        --enable-filter=scale,format,aformat,aresample,null,anull,trim,atrim,fps,setsar \
        --enable-filter=crop,transpose,hflip,vflip,rotate,split,asplit,xstack,sidedata \
        --enable-filter=alphaextract,alphamerge,copy,setparams,premultiply,unpremultiply \
        --enable-filter=lut,negate,apad,tpad \
    && make -j"$(nproc)" && make install

# The sources of the GPL programs in the image. A release publishes them next to it.
FROM ffmpeg-source AS gpl-download
WORKDIR /sources
RUN sed -i 's/^Types: deb$/Types: deb deb-src/' /etc/apt/sources.list.d/debian.sources \
    && apt-get update \
    && apt-get source --download-only \
        "x264=$(dpkg-query --show --showformat='${source:Version}' libx264-dev)" \
    && cp /ffmpeg.tar.xz "ffmpeg-${FFMPEG_VERSION}.tar.xz"
FROM scratch AS gpl-sources
COPY --from=gpl-download /sources /

# Runs on the build machine and cross-compiles, because emulated Rust builds are slow.
FROM --platform=${BUILDPLATFORM} rust:1.100.1-slim-trixie@sha256:bdf548b9314415469f081d13981d641e7720fb716ca288af2006993cdf8fd819 AS server
ARG TARGETARCH
RUN case "${TARGETARCH}" in \
        amd64) gcc=x86-64-linux-gnu target=x86_64-unknown-linux-gnu ;; \
        arm64) gcc=aarch64-linux-gnu target=aarch64-unknown-linux-gnu ;; \
        *) echo "unsupported architecture ${TARGETARCH}" >&2; exit 1 ;; \
    esac \
    && apt-get update \
    && apt-get install -y --no-install-recommends "gcc-${gcc}" "libc6-dev-${TARGETARCH}-cross" \
    && rustup target add "${target}" \
    && echo "${target}" > /rust-target
WORKDIR /src
COPY . .
ENV CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc
# Cargo goes by the times of files to find what has changed since its last build. That may have been
# of another worktree with newer files, so each build first gives all files a new time. The cache is
# locked, because another build could otherwise still write to it after that. All this can go once
# Cargo can compare the contents of files instead, which is `-Z checksum-freshness` for now.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target,id=sous-files-target-${TARGETARCH},sharing=locked \
    find apps packages -type f -exec touch {} + \
    && cargo build --release --locked -p sous-files --target "$(cat /rust-target)" \
    && cp "target/$(cat /rust-target)/release/sous-files" /sous-files

FROM debian
LABEL org.opencontainers.image.title="sous-files" \
      org.opencontainers.image.source="https://github.com/cookieMonsterDev/kitchen" \
      org.opencontainers.image.licenses="MIT AND GPL-2.0-or-later"
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates libaom3 libdav1d7 libmp3lame0 libopus0 libsharpyuv0 libvpx9 \
        libwebp7 libx264-164 zlib1g \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --uid 10001 --no-create-home --shell /usr/sbin/nologin sous \
    && install -d -m 0700 -o sous -g sous /data
COPY --from=ffmpeg /build/COPYING.GPLv2 /usr/share/doc/ffmpeg/
COPY --from=ffmpeg /opt/ffmpeg/bin/ /usr/local/bin/
COPY --from=server /sous-files /usr/local/bin/
USER sous
ENV SOUS_FILES_DATABASE_PATH=/data/sous-files.db
VOLUME /data
EXPOSE 8080
HEALTHCHECK --interval=10s --timeout=5s --start-period=30s CMD ["sous-files", "healthcheck"]
ENTRYPOINT ["sous-files"]
