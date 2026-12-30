[English](../gpu.md) | 한국어

# GPU와 플랫폼 확인

프로그램이 요청한 GPU 백엔드를 실제로 사용해야 합니다. `--gpu cuda`, `--gpu rocm`, `--gpu metal`은 서로 다른 기능을 선택하며, CPU 코드를 변환하거나 네트워크 너머로 GPU 메모리를 합쳐 주지 않습니다. `workers`를 확인하고 실제 워크로드를 실행해, 서비스 계정에서 장치/드라이버 접근이 되는지 검증하세요. 컨테이너에서 GPU를 쓰려면 추가로 호스트의 NVIDIA/CDI 또는 ROCm 런타임 설정이 필요합니다.

[지원 체크아웃](install.md#예제와-에이전트-지원-파일-내려받기)에서, [CUDA 드라이버 예제](../../examples/jobs/cuda.py)는 Python 표준 라이브러리와 설치된 NVIDIA 드라이버로 GPU 벡터 덧셈을 수행합니다. [Metal 예제](../../examples/jobs/metal.swift)는 Metal 컴퓨트 커널을 디스패치합니다.

```bash
(
  cd "$YLCC_SUPPORT_DIR"
  ylcc run --input examples/jobs/cuda.py --os linux --arch x86_64 --gpu cuda \
    --output result.json -- python3 examples/jobs/cuda.py
  ylcc run --input examples/jobs/metal.swift --os macos --arch aarch64 --gpu metal \
    --output result.json -- swift examples/jobs/metal.swift
)
```

macOS/Xcode 작업에는 네이티브 Mac 워커와 적절한 SDK가 필요합니다. Apple Silicon 노트북에서 Linux x86_64를 요청하면 조건에 맞는 워커가 선택될 뿐, 결과물이 macOS 실행 파일이 되지는 않습니다. 크로스 컴파일에는 관련 링커/sysroot/SDK와 명시적인 빌드 명령이 필요합니다. 에뮬레이션은 구현되어 있지 않습니다.

## 대시보드의 GPU 사용률

워커 목록은 호스트마다 사용률이 가장 높은 GPU의 값을 보여 줍니다. 워커를 열면 최근 1시간, 24시간, 7일의 추이를 볼 수 있습니다. 워커는 15초마다 측정합니다. `0%`는 유휴 상태이고, 대시는 현재 측정값이 없다는 뜻입니다. 이전 버전 워커, 연결이 끊긴 워커, `--no-metrics`로 실행한 워커도 대시로 표시됩니다.

Windows와 Linux에서는 NVIDIA의 `nvidia-smi`, 지원하는 Linux 장치에서는 DRM의 `gpu_busy_percent`, macOS에서는 IOAccelerator의 장치 사용률을 읽습니다. 호스트에서 실행 중인 모든 작업이 측정 대상입니다. 스케줄링에 쓰이는 CUDA, Metal 등의 백엔드는 별도로 표시합니다.
