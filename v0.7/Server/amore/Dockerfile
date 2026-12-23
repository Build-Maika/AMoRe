# AMoRe v0.7 - 接続・設定管理サーバー
FROM rust:1-bookworm AS build
# ビルドコンテキストは v0.7/（HDMI 機器と共用の Device/crates/amore-link を含めるため）。
WORKDIR /src/Server/amore
# Cargo.lock がある場合は一緒にコピーし、依存バージョンを固定してビルドする。
COPY Device/crates/amore-link /src/Device/crates/amore-link
COPY Server/amore/Cargo.toml Server/amore/Cargo.loc[k] ./
COPY Server/amore/src ./src
COPY Server/amore/assets ./assets
RUN cargo build --release

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
# カメラごとのコンテナを操作するための Docker CLI（ソケットはcompose.yamlでマウントする）。
COPY --from=docker:29-cli /usr/local/bin/docker /usr/local/bin/docker
COPY --from=build /src/Server/amore/target/release/amore /usr/local/bin/amore
EXPOSE 8443 8900/udp
ENTRYPOINT ["amore"]
CMD ["--config", "/config/AMoRe.yaml", "serve"]
