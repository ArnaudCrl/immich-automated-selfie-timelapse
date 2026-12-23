# Stage 1: Build frontend
FROM node:22-alpine AS frontend-build
WORKDIR /app/frontend
COPY frontend/package.json frontend/package-lock.json ./
RUN npm ci
COPY frontend/ ./
RUN npm run build

# Stage 2: Convert the MediaPipe face models to ONNX
FROM python:3.11-slim AS models-build
RUN case "$(uname -m)" in x86_64) tensorflow=tensorflow-cpu ;; *) tensorflow=tensorflow ;; esac && \
    pip install --no-cache-dir "$tensorflow==2.15.1" tf2onnx==1.16.1 onnx==1.15.0 "numpy<2"
WORKDIR /models
RUN python -c "import urllib.request; urllib.request.urlretrieve('https://storage.googleapis.com/mediapipe-models/face_landmarker/face_landmarker/float16/1/face_landmarker.task', 'face_landmarker.task')" && \
    echo "64184e229b263107bc2b804c6625db1341ff2bb731874b0bcc2fe6544e0bc9ff  face_landmarker.task" | sha256sum -c && \
    python -m zipfile -e face_landmarker.task . && \
    python -m tf2onnx.convert --opset 16 --tflite face_landmarks_detector.tflite --output face_mesh.onnx && \
    python -m tf2onnx.convert --opset 16 --tflite face_blendshapes.tflite --output face_expressions.onnx

# Stage 3: Build Rust binary
FROM ubuntu:24.04 AS rust-build
RUN apt-get update && apt-get install -y --no-install-recommends \
    curl ca-certificates \
    cmake g++ make pkg-config \
    libssl-dev libdlib-dev libatlas-base-dev liblapack-dev \
    && rm -rf /var/lib/apt/lists/*
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable
ENV PATH="/root/.cargo/bin:${PATH}"

# Use Microsoft's ONNX Runtime instead of the static library downloaded by the ort crate.
# The latter is built with AVX enabled and crashes at startup on CPUs without it,
# while Microsoft's build detects the CPU features at runtime.
# The version must match the one expected by the ort crate (2.0.0-rc.11 => 1.23).
RUN case "$(dpkg --print-architecture)" in \
        amd64) arch=x64; sha=1fa4dcaef22f6f7d5cd81b28c2800414350c10116f5fdd46a2160082551c5f9b ;; \
        arm64) arch=aarch64; sha=7c63c73560ed76b1fac6cff8204ffe34fe180e70d6582b5332ec094810241e5c ;; \
        *) echo "Unsupported architecture" >&2; exit 1 ;; \
    esac && \
    curl -fsSL -o /tmp/onnxruntime.tgz \
        "https://github.com/microsoft/onnxruntime/releases/download/v1.23.2/onnxruntime-linux-${arch}-1.23.2.tgz" && \
    echo "${sha}  /tmp/onnxruntime.tgz" | sha256sum -c && \
    mkdir -p /opt/onnxruntime && \
    tar -xzf /tmp/onnxruntime.tgz -C /opt/onnxruntime --strip-components=1 && \
    rm /tmp/onnxruntime.tgz
ENV ORT_LIB_LOCATION=/opt/onnxruntime/lib
ENV ORT_PREFER_DYNAMIC_LINK=1

WORKDIR /app

# Cache dependency build
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && \
    echo 'fn main() { println!("dummy"); }' > src/main.rs && \
    echo '' > src/lib.rs && \
    cargo build --release && \
    rm -rf src

# Build real binary
COPY src/ src/
RUN touch src/main.rs src/lib.rs && cargo build --release

# Stage 4: Runtime image
FROM ubuntu:24.04
RUN apt-get update && apt-get install -y --no-install-recommends \
    ffmpeg \
    libdlib19.1 \
    libatlas3-base \
    liblapack3 \
    libssl3 \
    libgomp1 \
    ca-certificates \
    curl \
    bzip2 \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app

# Download models
RUN mkdir -p models && \
    curl -fsSL -o models/dmhead_nomask_Nx3x224x224.onnx \
        https://github.com/PINTO0309/DMHead/releases/download/1.1.2/dmhead_nomask_Nx3x224x224.onnx && \
    echo "8dd5643923680b3a8e27507c4fc3d7331e0044a2554169e5658770d5b27fd122  models/dmhead_nomask_Nx3x224x224.onnx" | sha256sum -c && \
    curl -fsSL -o models/sgc_is_s_48x48.onnx \
        https://github.com/PINTO0309/SGC/releases/download/onnx/sgc_is_s_48x48.onnx && \
    echo "005daa03aaa0f7120d94300e1115633cd886f7846e4321af11854bfd880873da  models/sgc_is_s_48x48.onnx" | sha256sum -c && \
    curl -fsSL -o models/segformer_b0.onnx \
        https://github.com/yakhyo/face-parsing/releases/download/weights/segformer_b0.onnx && \
    echo "4054872cbc2e7a3c3c7249ecc5339ea3ee0781df20bf6a9210ba2cd26d42c04a  models/segformer_b0.onnx" | sha256sum -c && \
    curl -fsSL -o /tmp/shape_predictor.dat.bz2 \
        https://dlib.net/files/shape_predictor_68_face_landmarks.dat.bz2 && \
    echo "7d6637b8f34ddb0c1363e09a4628acb34314019ec3566fd66b80c04dda6980f5  /tmp/shape_predictor.dat.bz2" | sha256sum -c && \
    bzip2 -d < /tmp/shape_predictor.dat.bz2 > models/shape_predictor_68_face_landmarks.dat && \
    rm /tmp/shape_predictor.dat.bz2 && \
    apt-get purge -y --autoremove bzip2

# Copy artifacts from build stages
COPY --from=models-build /models/face_mesh.onnx /models/face_expressions.onnx ./models/
COPY --from=rust-build /opt/onnxruntime/lib/libonnxruntime.so.1 /usr/local/lib/
RUN ldconfig
COPY --from=rust-build /app/target/release/immich-timelapse ./
COPY --from=frontend-build /app/frontend/dist/ ./frontend/dist/

RUN mkdir -p output config

EXPOSE 5000
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -fs http://localhost:5000/api/health || exit 1
CMD ["./immich-timelapse"]
