[English](../jobs.md) | 한국어

# 잡 실행

## 작업 이력

`ylcc jobs list`는 최근 작업 50건을 요약해 보여 줍니다. `--limit 10 --offset 10`을 붙이면 11번째부터 10건을 조회합니다. 상세 정보는 `--full` 또는 `ylcc jobs show ID`로 확인합니다.
CLI부터 업데이트하세요. 이력이 많은 구버전 환경에서는 대시보드에서 대기 중이거나 실행 중인 작업과 상태가 불분명한 작업을 확인하고 모두 종료될 때까지 기다리세요. 구버전 CLI의 `update --apply`는 전체 이력을 가져오므로 [새 버전 설치 스크립트](install.md#기존-설치-업데이트)를 직접 실행하세요. v0.5.25부터 Hub는 500건 또는 32MiB를 넘는 상세 목록 요청을 통째로 거절합니다. 이 경우 구버전 CLI의 `status`가 작업 수를 0으로 표시할 수 있습니다. 용량 기준 정리에는 새 Hub가 필요합니다.

## 비동기 잡

비동기로 실행하려면 `--detach`를 붙이고 반환된 잡 `id`를 보관하세요.

```bash
ylcc jobs show JOB_ID
ylcc jobs logs JOB_ID [--follow]
ylcc jobs wait JOB_ID
ylcc jobs fetch JOB_ID
ylcc jobs cancel JOB_ID
```

`--detach` 없는 `run`과 `jobs wait`는 선언된 출력물을 자동으로 가져옵니다. 결과는 `~/.local/share/ylcc/results/JOB_ID/`에 저장되며 `--results-dir`로 바꿀 수 있습니다. `jobs fetch`는 실제 경로를 알려 줍니다. 출력물을 원격에 그대로 두려면 `--no-download`를 쓰세요. 결과가 프로젝트를 자동으로 덮어쓰는 일은 없습니다.

`jobs wait`는 Hub의 일시적인 오류나 워커의 `unknown` 상태가 해소될 때까지 최대 60초간 같은 잡 ID를 다시 조회합니다. CLI가 종료되면 `jobs wait JOB_ID`로 이어서 확인할 수 있습니다. 출력물 전송이 일시적으로 끊기면 재시도하고, 이미 체크섬이 일치하는 로컬 파일은 건너뜁니다.

Hub가 `idempotent_job_submit`을 지원하면 CLI는 같은 호출에서 타깃마다 요청 키를 만들어 제출을 재시도합니다. 제출 여부가 계속 불확실하면 다시 제출하기 전에 `jobs list`를 확인하세요. `jobs retry`는 새 잡을 만듭니다. 구형 Hub에는 제출을 한 번만 요청합니다.

`jobs show`와 대시보드는 잡이 대기 중인 이유를 표시합니다. `wait_reason_code`는 원인을 나타내고 `wait_reason`은 표시 문구를 담습니다. 명령이 시작되면 `started_at`과 `last_output_at`(Unix 초, 최대 5초 간격 갱신)으로 오래 걸리는 잡과 멈춘 잡을 구분할 수 있습니다. 로그에는 명령의 stdout/stderr만 들어갑니다. `--worker ID`는 특정 워커에서만 실행하고, `--tool NAME`은 감지된 모든 버전을 허용합니다.

timeout이나 cancel은 명령의 프로세스 그룹에 SIGTERM을 보내고 30초 뒤 SIGKILL을 보냅니다. 따라서 `trap cleanup EXIT TERM`으로 시뮬레이터 같은 외부 자원을 정리할 수 있습니다(Windows는 잡 객체를 즉시 종료). 잡이 실패·timeout·cancel로 끝나도 그때까지 생긴 선언 출력물은 수집됩니다.

## 제출 API

기존 잡 명세를 `POST /v1/jobs/idempotent`에 보내고 `Idempotency-Key` 헤더에 UUID를 지정합니다. 같은 인증 주체가 같은 키와 명세를 보내면 24시간 동안 현재 잡을 반환합니다. 명세가 다르면 HTTP 409, 그 사이 잡이 삭제되면 HTTP 410을 반환합니다. `POST /v1/jobs`는 호출할 때마다 새 잡을 만듭니다.

## 입력과 실행 규칙

```mermaid
sequenceDiagram
    participant A as CLI / agent
    participant H as Hub
    participant W as Matching worker
    A->>A: Resolve task (one job per target)
    A->>A: Select files and freeze input bytes
    A->>H: Ask which content hashes are missing
    A->>H: Upload missing blobs once + submit jobs
    H-->>A: Job IDs (queued immediately if busy)
    W->>H: Outbound connection + capabilities
    H->>W: Assign one durable attempt
    W->>W: Prepare environment on first use + restore caches + writable checkout
    W-->>H: Stream logs and durable outcome
    W->>W: Keep caches for the next run on this worker
    W->>H: Upload declared results
    A->>H: Wait / fetch
    H-->>A: Results in job-specific folder
```

`--input`을 반복해 파일/폴더를 선택하거나, 프로젝트 전체에는 `--project`를, 로컬 파일이 필요 없는 명령에는 명시적으로 `--no-input`을 쓰세요. 디렉터리 탐색은 Git의 ignore 규칙을 따르며, 추적 중인 파일은 커밋하지 않은 변경을 포함한 현재 작업 내용을 사용합니다. 무시된 **파일**을 명시적으로 선택하면 그 파일만 포함됩니다. 경로 마지막 부분의 `*`(`build/*.dylib`)는 그 디렉터리에서 일치하는 파일을 무시 여부와 관계없이 선택하며, 일치하는 파일이 없으면 실패합니다. 버전에 따라 이름이 바뀌는 생성 파일에 쓰세요. 생성된 파일이나 자격 증명을 포함하기 전에 `manifest`로 확인하세요. 심볼릭 링크는 선택 범위 밖으로 따라가지 않고 거부됩니다.

입력은 제출 후 변경되지 않습니다. 로컬 파일을 바꾸면 다음 제출에 반영됩니다. 시도마다 새로운 쓰기 가능한 체크아웃을 받습니다. 선언된 상대 출력 경로만 수집됩니다. 암묵적인 무거운 로컬 폴백, 다른 워커에서의 자동 재시도, 아키텍처 간 에뮬레이션은 일어나지 않습니다. 연결이 끊긴/`unknown` 상태의 시도는 원래 프로세스가 아직 살아 있을 수 있으므로, 다시 제출하기 전에 확인이 필요합니다. 워커나 컴퓨터가 다시 시작되면, 워커는 중단된 시도의 명령과 컨테이너가 남아 있지 않은 것을 확인한 뒤 `failed`로 처리하고 자리를 비웁니다.
