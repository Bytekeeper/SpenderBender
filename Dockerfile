# syntax=docker/dockerfile:1
FROM debian:trixie-slim AS models
ADD --checksum=sha256:d73e0058b7a8086bbd57f3d10b8bcd4ff95363f67e06e2762b5e814fe9c9410e --chmod=644 https://huggingface.co/PaddlePaddle/PP-OCRv6_small_det_onnx/resolve/28fe5895c24fd108c19eb3e8479f4ab385fbfc62/inference.onnx /models/pp-ocrv6_small_det.onnx
ADD --checksum=sha256:5435fd747c9e0efe15a96d0b378d5bd157e9492ed8fd80edf08f30d02fa24634 --chmod=644 https://huggingface.co/PaddlePaddle/PP-OCRv6_small_rec_onnx/resolve/b8f84f0b80c529de40b4fbb3544b84fa7233a513/inference.onnx /models/pp-ocrv6_small_rec.onnx
ADD --checksum=sha256:b5f2bfe2bdd9448429e3e82b51c789775d9b42f2403d082b00662eb77e401c5d --chmod=644 https://raw.githubusercontent.com/PaddlePaddle/PaddleOCR/v3.8.0/ppocr/utils/dict/ppocrv6_dict.txt /models/ppocrv6_dict.txt

FROM rust:1-slim-trixie AS build
RUN apt-get update && apt-get install -y --no-install-recommends gcc g++ libc6-dev make
WORKDIR /src
COPY . .
# Full link-time optimization takes minutes longer.
ENV CARGO_PROFILE_RELEASE_LTO=thin
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,target=/src/target \
    cargo build --release --locked -p spenben && cp target/release/spenben /usr/local/bin/

FROM debian:trixie-slim
WORKDIR /app
COPY --from=models /models models
COPY --from=build /usr/local/bin/spenben /usr/local/bin/
COPY formats formats
USER 1000:1000
ENTRYPOINT ["spenben"]
CMD ["serve", "--listen", "0.0.0.0:8080"]
