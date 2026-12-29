FROM rust:1-trixie AS build
RUN apt-get update && apt-get install -y libwebkit2gtk-4.1-dev libssl-dev libayatana-appindicator3-dev librsvg2-dev patchelf pkg-config
ENV CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
WORKDIR /app
COPY . .
RUN mkdir -p dist && cd src-tauri && cargo build --release --no-default-features

FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates libwebkit2gtk-4.1-0 libayatana-appindicator3-1 librsvg2-2 && rm -rf /var/lib/apt/lists/*
COPY --from=build /app/src-tauri/target/release/RapidRAW /usr/local/bin/RapidRAW
ENV PREVIEW_DIR=/previews
VOLUME /previews
EXPOSE 2284
CMD ["RapidRAW", "preview-server"]
