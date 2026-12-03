# syntax=docker/dockerfile:1
FROM rust:1-alpine AS build
WORKDIR /src
COPY . .
# `8ball --version` reads this at compile time; image.yaml passes the release tag.
ARG EIGHTBALL_VERSION
RUN cargo build --release --locked -p cli && cp target/release/8ball /8ball

FROM gcr.io/distroless/static:nonroot
LABEL org.opencontainers.image.source=https://github.com/Tanguille/8-ball
COPY --from=build /8ball /8ball
ENV EIGHTBALL_LISTEN=0.0.0.0:8080
EXPOSE 8080
ENTRYPOINT ["/8ball"]
CMD ["serve"]
