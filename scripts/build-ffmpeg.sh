#!/usr/bin/env bash
# Builds the media helper's FFmpeg: static libraries (libavformat, libavcodec, libavfilter, libswscale,
# libswresample) and the codec libraries they link, from pinned tarballs checked by sha256, into a prefix.
#
#   scripts/build-ffmpeg.sh [--h264] [--programs] [--jobs N] [--cache DIR] [--only STEP,...] PREFIX
#   scripts/build-ffmpeg.sh --fetch --cache DIR
#
# - PREFIX gets lib/, include/ and lib/pkgconfig/. Build ffmpeg-next against it with PKG_CONFIG_PATH=PREFIX/lib/pkgconfig
#   and FFMPEG_DIR unset (with FFMPEG_DIR, ffmpeg-sys-next links FFmpeg's own libraries and not the codec libraries),
#   its `static` feature, and default-features = false (its default `device` needs libavdevice, which is not built).
#   mr-moqui's ./moq build calls it with target/gpl-helper/ffmpeg-<version>.
# - The build is skipped when PREFIX holds a stamp that matches this script (its pins and enable lists), the flags,
#   the compiler and the environment's flags. A PREFIX with another stamp, or a partial build of this script's, is
#   removed and built again; a PREFIX that is neither empty nor this script's is refused. One build per PREFIX at a
#   time: PREFIX.lock is held while it runs.
# - --h264: the operator's build. Adds x264 (GPL-2.0-or-later, so --enable-gpl), FFmpeg's own AAC encoder and, on
#   macOS, the VideoToolbox H.264 encoder. Without it the FFmpeg built is LGPLv3 and encodes only royalty-free codecs.
# - --programs: also builds the ffmpeg and ffprobe programs, for verification in a throwaway prefix. The shipped
#   helper links the libraries alone.
# - --only: builds the named steps alone (libvpx, opus, lame, svtav1, dav1d, x264, ffmpeg) into a PREFIX that is empty
#   or this script's, and removes its stamp, so the next full run builds everything again.
# - --cache: where the tarballs are kept (default: PREFIX's parent directory's ffmpeg-downloads). A tarball there with
#   the pinned sha256 is not downloaded again, so a cache filled beforehand builds with no network.
# - --fetch: downloads every pinned tarball (x264's too) into --cache, checks each sha256, and builds nothing: for a
#   source release (mr-moqui's ./moq source-archive) that builds offline.
#
# Needs a C toolchain, make, cmake and ninja (SVT-AV1), meson (dav1d), pkg-config or pkgconf (FFmpeg's configure),
# curl, tar with xz, zlib's headers (zlib1g-dev, zlib-devel; macOS has them), and nasm on x86-64. Paths may not
# contain spaces. Hardware video: VideoToolbox on macOS is built in; VAAPI (libva) and NVENC and NVDEC
# (nv-codec-headers) on Linux are not built here yet.
#
# The libraries carry no path of the machine that built them: sources are compiled with -ffile-prefix-map, and the
# configuration strings FFmpeg and libvpx embed have the prefix replaced by "<prefix>".
set -euo pipefail
# Bash 3.2 (macOS's /bin/bash) counts an empty array as unset under set -u: arrays expand as ${a[@]+"${a[@]}"}. It
# also runs $(...) without set -e, so the steps return values in variables rather than through command substitution.

# ---- Pins. Moving one changes this script, so every prefix it built is rebuilt. ----
# The release tarballs of FFmpeg (signed), dav1d, Opus and LAME are fixed files. libvpx, SVT-AV1 and x264 publish none:
# theirs are archives GitHub and GitLab generate from a tag or commit, whose bytes are not guaranteed to stay the same
# (a change shows as a sha256 mismatch). mr-moqui's source release (./moq source-archive) carries every tarball as
# built.
FFMPEG_VERSION=8.0.4
FFMPEG_URL=https://ffmpeg.org/releases/ffmpeg-$FFMPEG_VERSION.tar.xz
FFMPEG_SHA256=4ac09a40b68b0d5328c195b264ed92021d821bfc26dfba80c3be25c47aec2e3a
LIBVPX_VERSION=1.17.0 # BSD-3-Clause
LIBVPX_URL=https://github.com/webmproject/libvpx/archive/refs/tags/v$LIBVPX_VERSION.tar.gz
LIBVPX_SHA256=1020f184046187baa2985dbde38e0691f49c44088bca7a1842b0236c6081dc0a
SVTAV1_VERSION=4.3.0 # BSD-3-Clause-Clear
SVTAV1_URL=https://gitlab.com/AOMediaCodec/SVT-AV1/-/archive/v$SVTAV1_VERSION/SVT-AV1-v$SVTAV1_VERSION.tar.gz
SVTAV1_SHA256=95ce8fc2381ba707e65ac8b9b2e165915bfbe9cd4d2f7b0f58d64ce31bd98f6d
DAV1D_VERSION=1.5.5 # BSD-2-Clause
DAV1D_URL=https://downloads.videolan.org/pub/videolan/dav1d/$DAV1D_VERSION/dav1d-$DAV1D_VERSION.tar.xz
DAV1D_SHA256=ca96b1d0ba3f01f55de7231d775892b64994ba061aaeeaaa4f662a390b3abf9e
OPUS_VERSION=1.6.1 # BSD-3-Clause
OPUS_URL=https://downloads.xiph.org/releases/opus/opus-$OPUS_VERSION.tar.gz
OPUS_SHA256=6ffcb593207be92584df15b32466ed64bbec99109f007c82205f0194572411a1
LAME_VERSION=3.100 # LGPL-2.0-or-later
LAME_URL=https://downloads.sourceforge.net/project/lame/lame/$LAME_VERSION/lame-$LAME_VERSION.tar.gz
LAME_SHA256=ddfe36cab873794038ae2c1210557ad34857a4b6bdc515785d1da9e175b1da1e
# x264 (GPL-2.0-or-later, --h264 only): the head of its stable branch.
X264_VERSION=b35605ace3ddf7c1a5d67a2eb553f034aef41d55
X264_URL=https://code.videolan.org/videolan/x264/-/archive/$X264_VERSION/x264-$X264_VERSION.tar.gz
X264_SHA256=cd71a7515b0e9a012e1ac9b1f8415bebcaf6fc97d4db32286642ac4c0fbe24f9

# ---- What FFmpeg has. What is not listed here is not in the helper: the list is the attack surface. ----
# Only local files and pipes: no network protocol, and no playlist demuxer (hls, concat, ffconcat), so a file cannot
# make the helper read another file or a URL.
FF_PROTOCOLS=file,pipe
# What people upload: MP4, MOV, M4A and 3GP (mov), MKV and WebM, AVI, WMV and WMA (asf), Ogg, WAV, AIFF, CAF, MP3,
# FLAC, raw AAC (ADTS), AMR, MPEG-TS, MPEG-PS and raw MPEG video (.mpg, .vob); PNG (image_png_pipe) for the images the
# server composes over a video.
# The mov demuxer follows data references (drefs) to other files when asked: the helper opens every input with
# enable_drefs=0 and protocol_whitelist and format_whitelist set (the helper's job, not this build's).
FF_DEMUXERS=mov,matroska,avi,asf,ogg,wav,aiff,caf,mp3,flac,aac,amr,amrnb,amrwb,mpegts,mpegps,mpegvideo,image_png_pipe
FF_PARSERS=h264,hevc,vp8,vp9,av1,mpeg4video,mpegvideo,h263,vc1,aac,ac3,mpegaudio,opus,vorbis,flac,amr,mjpeg,png
FF_DECODERS_VIDEO=h264,hevc,vp8,vp9,libdav1d,mpeg1video,mpeg2video,mpeg4,msmpeg4v2,msmpeg4v3,h263,mjpeg,png,wmv1,wmv2,wmv3,vc1
FF_DECODERS_AUDIO=aac,ac3,eac3,mp3,mp3float,mp2,mp2float,opus,vorbis,flac,alac,amrnb,amrwb,wmav1,wmav2,wmapro,gsm_ms,adpcm_g722,adpcm_g726,adpcm_ima_wav,adpcm_ima_qt,adpcm_ms
FF_DECODERS_PCM=pcm_s16le,pcm_s16be,pcm_s24le,pcm_s24be,pcm_s32le,pcm_s32be,pcm_f32le,pcm_f32be,pcm_f64le,pcm_f64be,pcm_u8,pcm_s8,pcm_alaw,pcm_mulaw
FF_DECODERS=$FF_DECODERS_VIDEO,$FF_DECODERS_AUDIO,$FF_DECODERS_PCM
# Royalty-free (plan D22): VP8 and VP9 (libvpx), AV1 (SVT-AV1), Opus, MP3 (LAME); PCM for phone audio; JPEG and PNG
# for posters. No libwebp: the server makes a WebP from the JPEG or PNG when it wants one.
FF_ENCODERS=libvpx_vp8,libvpx_vp9,libsvtav1,libopus,libmp3lame,pcm_s16le,pcm_mulaw,pcm_alaw,mjpeg,png
# pcm_s16le (the s16le format): raw 16-bit PCM for speech to text. Configure takes these by their source names
# (pcm_s16le, image_png_pipe) and ignores a name it does not know without a word.
FF_MUXERS=webm,matroska,ogg,opus,mp3,wav,pcm_s16le,mp4,ipod,image2,mjpeg
FF_BSFS=aac_adtstoasc,extract_extradata,vp9_superframe,h264_mp4toannexb,hevc_mp4toannexb
# The presets' filters (buffer, abuffer and their sinks are always built). No drawtext (labels are PNG inputs), and no
# movie or amovie (they read files).
FF_FILTERS=scale,format,fps,setsar,setdar,pad,crop,overlay,hstack,vstack,xstack,transpose,hflip,vflip,thumbnail,bwdif,color,concat,split,trim,setpts,null,aresample,aformat,loudnorm,volume,atrim,asetpts,amix,apad,adelay,anull,anullsrc,asplit
# Hardware decoding on macOS.
FF_HWACCELS_DARWIN=h264_videotoolbox,hevc_videotoolbox,vp9_videotoolbox
# --h264 adds these.
FF_ENCODERS_H264=libx264,aac
FF_ENCODERS_H264_DARWIN=h264_videotoolbox

# The header comment, up to the first line that is not one.
usage() { awk 'NR == 1 { next } /^#/ { sub(/^# ?/, ""); print; next } { exit }' "$0"; }
die() { printf 'build-ffmpeg: %s\n' "$*" >&2; exit 1; }
log() { printf 'build-ffmpeg: %s\n' "$*" >&2; }
sha256() { if command -v sha256sum >/dev/null; then sha256sum "$1" | cut -d' ' -f1; else shasum -a 256 "$1" | cut -d' ' -f1; fi; }

# fetch NAME URL SHA256: sets TARBALL to the checked tarball in the cache.
fetch() {
    local name=$1 url=$2 sum=$3 got
    TARBALL=$CACHE/$name
    if [ -f "$TARBALL" ] && [ "$(sha256 "$TARBALL")" = "$sum" ]; then return 0; fi
    log "downloading $url"
    PART=$(mktemp "$CACHE/.$name.part.XXXXXX") || die "cannot make a file in $CACHE"
    curl -fsSL --retry 3 --proto '=https' --proto-redir '=https' -o "$PART" "$url" || die "download failed: $url"
    got=$(sha256 "$PART") || die "cannot checksum $PART"
    [ "$got" = "$sum" ] || die "sha256 mismatch for $url: got $got, want $sum"
    # readable as any downloaded file is (mktemp makes it private), since a source release copies the cache
    chmod 644 "$PART" && mv "$PART" "$TARBALL" || die "cannot move the download to $TARBALL"
    PART=''
}

# The tarballs by the file names their steps keep them under.
fetch_all() {
    fetch "libvpx-$LIBVPX_VERSION.tar.gz" "$LIBVPX_URL" "$LIBVPX_SHA256"
    fetch "$(basename "$OPUS_URL")" "$OPUS_URL" "$OPUS_SHA256"
    fetch "$(basename "$LAME_URL")" "$LAME_URL" "$LAME_SHA256"
    fetch "$(basename "$SVTAV1_URL")" "$SVTAV1_URL" "$SVTAV1_SHA256"
    fetch "$(basename "$DAV1D_URL")" "$DAV1D_URL" "$DAV1D_SHA256"
    fetch "$(basename "$X264_URL")" "$X264_URL" "$X264_SHA256"
    fetch "$(basename "$FFMPEG_URL")" "$FFMPEG_URL" "$FFMPEG_SHA256"
}

H264=0 PROGRAMS=0 JOBS=${BUILD_JOBS:-4} CACHE='' ONLY='' PREFIX='' FETCH=0
while [ $# -gt 0 ]; do
    case $1 in
        --h264) H264=1 ;;
        --programs) PROGRAMS=1 ;;
        --jobs) JOBS=${2:?--jobs needs a number}; shift ;;
        --cache) CACHE=${2:?--cache needs a directory}; shift ;;
        --only) ONLY=${2:?--only needs steps}; shift ;;
        --fetch) FETCH=1 ;;
        -h|--help) usage; exit 0 ;;
        -*) die "unknown option $1 (--help)" ;;
        *) [ -z "$PREFIX" ] || die "one prefix only"; PREFIX=$1 ;;
    esac
    shift
done
PART=''
if [ "$FETCH" = 1 ]; then
    [ -z "$PREFIX" ] || die "--fetch builds nothing and takes no prefix"
    [ -n "$CACHE" ] || die "--fetch needs --cache DIR"
    command -v curl >/dev/null || die "missing tools: curl"
    mkdir -p "$CACHE"
    CACHE=$(cd "$CACHE" && pwd) || exit 1
    trap '[ -z "$PART" ] || rm -f "$PART"' EXIT
    trap 'exit 130' INT TERM
    fetch_all
    log "every pinned tarball is in $CACHE"
    exit 0
fi
[ -n "$PREFIX" ] || { usage >&2; exit 1; }
case $JOBS in ''|*[!0-9]*) die "--jobs must be a number" ;; esac
# Autotools, libvpx's configure and FFmpeg's do not take paths with spaces; say so before anything is made.
no_space() { case $2 in *[[:space:]]*) die "$1 may not contain spaces: '$2'" ;; esac; }
no_space PREFIX "$PREFIX"
[ -z "$CACHE" ] || no_space --cache "$CACHE"
mkdir -p "$PREFIX"
PREFIX=$(cd "$PREFIX" && pwd) || exit 1
no_space PREFIX "$PREFIX"
CACHE=${CACHE:-$(dirname "$PREFIX")/ffmpeg-downloads}
mkdir -p "$CACHE"
CACHE=$(cd "$CACHE" && pwd) || exit 1
no_space --cache "$CACHE"
WORK=$PREFIX.work
LOCK=$PREFIX.lock
OS=$(uname -s) ARCH=$(uname -m)

# One build per prefix: a lock directory, removed on exit, with the part file of a download cut short.
cleanup() { [ -z "$PART" ] || rm -f "$PART"; rmdir "$LOCK" 2>/dev/null || true; }
waited=0
until mkdir "$LOCK" 2>/dev/null; do
    [ "$waited" -lt 3600 ] || die "$LOCK is still held after an hour; remove it if no build is running"
    [ "$waited" -gt 0 ] || log "waiting for another build of $PREFIX ($LOCK)"
    sleep 5
    waited=$((waited + 5))
done
trap cleanup EXIT
trap 'exit 130' INT TERM

STAMP_FILE=$PREFIX/.build-ffmpeg-stamp
PARTIAL_FILE=$PREFIX/.build-ffmpeg-partial
CC_VERSION=$( (${CC:-cc} --version 2>/dev/null || true) | head -n 1)
STAMP="script=$(sha256 "$0") h264=$H264 programs=$PROGRAMS os=$OS arch=$ARCH cc=$CC_VERSION"
STAMP="$STAMP macosx=${MACOSX_DEPLOYMENT_TARGET:-} cflags=${CFLAGS:-} cxxflags=${CXXFLAGS:-} ldflags=${LDFLAGS:-}"

steps='libvpx opus lame svtav1 dav1d'
[ "$H264" = 1 ] && steps="$steps x264"
steps="$steps ffmpeg"
if [ -n "$ONLY" ]; then
    for s in ${ONLY//,/ }; do case " libvpx opus lame svtav1 dav1d x264 ffmpeg " in *" $s "*) ;; *) die "unknown step $s" ;; esac; done
    steps=${ONLY//,/ }
fi
wants() { case " $steps " in *" $1 "*) return 0 ;; esac; return 1; }

ours=0
{ [ -f "$STAMP_FILE" ] || [ -f "$PARTIAL_FILE" ]; } && ours=1
[ "$ours" = 1 ] || [ -z "$(ls -A "$PREFIX")" ] || die "$PREFIX is not empty and was not built by this script"
if [ -z "$ONLY" ]; then
    if [ -f "$STAMP_FILE" ] && [ "$(cat "$STAMP_FILE")" = "$STAMP" ]; then
        log "$PREFIX is up to date"
        exit 0
    fi
    if [ "$ours" = 1 ]; then
        log "removing the old build in $PREFIX"
        rm -rf "$PREFIX" "$WORK"
        mkdir -p "$PREFIX"
    fi
fi
# A partial build until the stamp is written: --only never writes one, so the next full run starts again.
rm -f "$STAMP_FILE"
touch "$PARTIAL_FILE"

# The tools, checked before anything is built.
missing=''
need() { command -v "$1" >/dev/null || missing="$missing $1"; }
need curl; need tar; need make; need "${CC:-cc}"
if wants svtav1; then need cmake; need ninja; fi
if wants dav1d; then need meson; need ninja; fi
if wants ffmpeg; then command -v pkg-config >/dev/null || command -v pkgconf >/dev/null || missing="$missing pkg-config"; fi
if [ "$ARCH" = x86_64 ] && { wants libvpx || wants svtav1 || wants dav1d || wants x264 || wants ffmpeg; }; then need nasm; fi
[ -z "$missing" ] || die "missing tools:$missing"
# By name, so FFmpeg's configuration string names no path of this machine.
PKG_CONFIG=pkg-config
command -v pkg-config >/dev/null || PKG_CONFIG=pkgconf

if [ "$OS" = Darwin ]; then
    # The oldest macOS the Rust target supports, so the libraries link without warnings.
    export MACOSX_DEPLOYMENT_TARGET=${MACOSX_DEPLOYMENT_TARGET:-11.0}
fi
# Source and build paths, and the prefix, out of __FILE__ strings and debug info.
PREFIX_MAP="-ffile-prefix-map=$WORK/src/= -ffile-prefix-map=$PREFIX/="
export PKG_CONFIG_PATH=$PREFIX/lib/pkgconfig
export CFLAGS="${CFLAGS:-} -O2 -fPIC -I$PREFIX/include $PREFIX_MAP"
export CXXFLAGS="${CXXFLAGS:-} -O2 -fPIC $PREFIX_MAP"
export LDFLAGS="${LDFLAGS:-} -L$PREFIX/lib"

# unpack NAME URL SHA256 [FILE]: sets SRC to a fresh source directory under WORK.
unpack() {
    fetch "${4:-$(basename "$2")}" "$2" "$3"
    SRC=$WORK/src/$1
    rm -rf "$SRC" && mkdir -p "$SRC" || die "cannot make $SRC"
    tar -xf "$TARBALL" -C "$SRC" --strip-components=1 || die "cannot unpack $TARBALL"
}

# scrub FILE: the prefix and the work directory, as configure wrote them into a source file, become placeholders.
scrub() {
    awk -v w="$WORK" -v p="$PREFIX" '{
        while ((i = index($0, w)) > 0) $0 = substr($0, 1, i - 1) "<work>" substr($0, i + length(w))
        while ((i = index($0, p)) > 0) $0 = substr($0, 1, i - 1) "<prefix>" substr($0, i + length(p))
        print
    }' "$1" > "$1.tmp" && mv "$1.tmp" "$1" || die "cannot rewrite $1"
}

# libs_private PC FLAGS...: on Linux, a static link of the library needs these; add any its .pc file leaves out.
# (SVT-AV1 1.x and later and dav1d's meson write them; this keeps an older or odd build linkable.)
libs_private() {
    local pc=$1 flag add=''
    shift
    [ "$OS" = Linux ] && [ -f "$pc" ] || return 0
    for flag in "$@"; do grep -q -- "^Libs.*$flag" "$pc" || add="$add $flag"; done
    [ -n "$add" ] || return 0
    if grep -q '^Libs.private:' "$pc"; then
        awk -v add="$add" '/^Libs.private:/ { $0 = $0 add } { print }' "$pc" > "$pc.tmp"
    else
        { cat "$pc"; printf 'Libs.private:%s\n' "$add"; } > "$pc.tmp"
    fi
    mv "$pc.tmp" "$pc" || die "cannot rewrite $pc"
}

TIMES=$PREFIX/build-times.txt
timed() {
    local step=$1 start=$SECONDS
    shift
    log "building $step"
    "$@"
    printf '%s %ss\n' "$step" $((SECONDS - start)) | tee -a "$TIMES" >&2
}

build_libvpx() {
    local target=''
    unpack libvpx "$LIBVPX_URL" "$LIBVPX_SHA256" "libvpx-$LIBVPX_VERSION.tar.gz"
    # libvpx's configure knows Darwin by version (to darwin25 in 1.17) and takes arm64-darwin-gcc for iOS: name a
    # macOS one it knows, so a newer macOS needs no new libvpx. MACOSX_DEPLOYMENT_TARGET sets the oldest it runs on.
    if [ "$OS-$ARCH" = Darwin-arm64 ]; then target=--target=arm64-darwin20-gcc; fi
    (cd "$SRC" && ./configure --prefix="$PREFIX" $target --enable-static --disable-shared --enable-pic \
        --disable-examples --disable-tools --disable-docs --disable-unit-tests \
        --disable-vp8-decoder --disable-vp9-decoder --enable-vp8-encoder --enable-vp9-encoder)
    # vpx_codec_build_config() returns the configure line.
    scrub "$SRC/vpx_config.c"
    (cd "$SRC" && make -j"$JOBS" && make install)
}

build_opus() {
    unpack opus "$OPUS_URL" "$OPUS_SHA256"
    (cd "$SRC" && ./configure --prefix="$PREFIX" --enable-static --disable-shared --with-pic \
        --disable-doc --disable-extra-programs && make -j"$JOBS" && make install)
}

build_lame() {
    unpack lame "$LAME_URL" "$LAME_SHA256"
    # The library alone: no lame program, and no mpglib decoder (FFmpeg decodes MP3 itself).
    (cd "$SRC" && ./configure --prefix="$PREFIX" --enable-static --disable-shared --with-pic \
        --disable-frontend --disable-decoder --disable-gtktest && make -j"$JOBS" && make install)
}

build_svtav1() {
    unpack svtav1 "$SVTAV1_URL" "$SVTAV1_SHA256"
    # No LTO: with GCC SVT-AV1 would install objects of GCC's LTO bytecode, which rustc's linker (rust-lld on Linux)
    # cannot read, so the helper's link finds none of its symbols.
    cmake -S "$SRC" -B "$SRC/build" -G Ninja -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX="$PREFIX" \
        -DCMAKE_INSTALL_LIBDIR=lib -DBUILD_SHARED_LIBS=OFF -DBUILD_APPS=OFF -DBUILD_TESTING=OFF \
        -DCMAKE_POSITION_INDEPENDENT_CODE=ON -DSVT_AV1_LTO=OFF
    cmake --build "$SRC/build" -j "$JOBS"
    cmake --install "$SRC/build"
    libs_private "$PREFIX/lib/pkgconfig/SvtAv1Enc.pc" -lpthread -lm
}

build_dav1d() {
    unpack dav1d "$DAV1D_URL" "$DAV1D_SHA256"
    meson setup "$SRC/build" "$SRC" --prefix="$PREFIX" --libdir=lib --buildtype=release \
        --default-library=static -Denable_tools=false -Denable_tests=false -Denable_examples=false
    ninja -C "$SRC/build" -j "$JOBS"
    ninja -C "$SRC/build" install
    libs_private "$PREFIX/lib/pkgconfig/dav1d.pc" -lpthread -ldl -lm
}

build_x264() {
    unpack x264 "$X264_URL" "$X264_SHA256"
    (cd "$SRC" && ./configure --prefix="$PREFIX" --enable-static --enable-pic --disable-cli --disable-opencl \
        && make -j"$JOBS" && make install)
}

build_ffmpeg() {
    local encoders=$FF_ENCODERS hw=() gpl=() programs=(--disable-programs)
    unpack ffmpeg "$FFMPEG_URL" "$FFMPEG_SHA256"
    if [ "$H264" = 1 ]; then encoders="$encoders,$FF_ENCODERS_H264"; gpl=(--enable-gpl --enable-libx264); fi
    if [ "$OS" = Darwin ]; then
        hw=(--enable-videotoolbox --enable-hwaccel="$FF_HWACCELS_DARWIN")
        if [ "$H264" = 1 ]; then encoders="$encoders,$FF_ENCODERS_H264_DARWIN"; fi
    fi
    if [ "$PROGRAMS" = 1 ]; then programs=(--enable-ffmpeg --enable-ffprobe); fi
    # FFmpeg's configure reads no CFLAGS or LDFLAGS: the prefix's headers and libraries go in by --extra-*, which LAME
    # needs (it has no .pc file; the other libraries come through pkg-config).
    (cd "$SRC" && ./configure --prefix="$PREFIX" --pkg-config="$PKG_CONFIG" --pkg-config-flags=--static \
        --extra-cflags="-I$PREFIX/include $PREFIX_MAP" --extra-ldflags="-L$PREFIX/lib" \
        --disable-everything --disable-autodetect --disable-network --disable-doc --disable-debug \
        --enable-static --disable-shared --enable-version3 --enable-pic ${programs[@]+"${programs[@]}"} --disable-avdevice \
        --enable-zlib --enable-libvpx --enable-libsvtav1 --enable-libdav1d --enable-libopus --enable-libmp3lame \
        ${gpl[@]+"${gpl[@]}"} ${hw[@]+"${hw[@]}"} \
        --enable-protocol="$FF_PROTOCOLS" --enable-demuxer="$FF_DEMUXERS" --enable-parser="$FF_PARSERS" \
        --enable-decoder="$FF_DECODERS" --enable-encoder="$encoders" --enable-muxer="$FF_MUXERS" \
        --enable-bsf="$FF_BSFS" --enable-filter="$FF_FILTERS")
    # FFMPEG_CONFIGURATION (avformat_configuration() and the rest) is the configure line.
    scrub "$SRC/config.h"
    (cd "$SRC" && make -j"$JOBS" && make install)
}

for step in $steps; do timed "$step" "build_$step"; done

if [ -z "$ONLY" ]; then
    rm -rf "$WORK" "$PARTIAL_FILE"
    printf '%s\n' "$STAMP" > "$STAMP_FILE"
fi
log "done: $PREFIX"
