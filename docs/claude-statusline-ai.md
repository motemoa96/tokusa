# AI 에이전트에게 Claude 상태줄 등록과 되돌리기 맡기기

**등록 요청문**

> docs/claude-statusline-ai.md를 따라 이 PC의 Claude Code에 tokusa 상태줄을 등록해 주세요. 확인과 백업 뒤 변경안을 보여 주고 제 승인을 기다리세요. 설정 내용과 설정 폴더 경로는 채팅에 쓰지 마세요.

**되돌리기 요청문**

> docs/claude-statusline-ai.md로 등록한 tokusa 상태줄을 되돌려 주세요. 현재 설정을 백업하고 제 승인을 받은 뒤 다른 변경은 그대로 두세요. 설정 내용과 설정 폴더 경로는 채팅에 쓰지 마세요.

[README로 돌아가기](../README.md#claude-상태줄-등록과-되돌리기) · [직접 등록한 경우의 복원](claude-statusline.md#5-되돌린-뒤-연결-끄기)

이 안내는 상태줄 방식 전용입니다. CLI 조회를 쓸 때는 등록하지 마세요. 이 문서로 등록했다면 전환 전 위 되돌리기 요청문으로 원래 상태줄을 복원하세요.

## 규칙

- 신뢰하는 저장소의 [전용 스크립트](../scripts/claude-statusline.ps1)만 일반 권한으로 호출하세요. 설정·백업·기존 명령·환경 변수 전체를 열거나 출력하지 마세요. 파일은 스크립트가 로컬에서 비교합니다. 확인 코드는 후속 호출에만 씁니다.
- **시작 전 확인과 적용 직전 승인** 때만 질문합니다. 거절·실패·예상 밖 출력이면 단계와 분류만 알리고 멈추세요. 재시도·우회·오류 원문 전송은 하지 마세요.
- Claude Code가 맡으면 현재 세션은 유지하세요. [실행 중 반영](https://code.claude.com/docs/en/settings#when-edits-take-effect)되거나 [ConfigChange](https://code.claude.com/docs/en/hooks#configchange)가 막을 수 있습니다. 적용 시점과 자체 편집 권한은 미확인입니다. 마지막 비교 직후의 동시 저장과 도구 자체 기록은 남는 위험입니다.

## 순서

**1. 해당하는 한 묶음만 묻습니다.**

- 등록 “회사나 다른 앱이 설정을 관리하나요? 지금 상태줄이 있나요? 다른 Claude Code 창과 설정 편집기를 닫으셨나요? tokusa에서 Claude를 연결하셨나요?”
- 되돌리기 “회사나 다른 앱이 설정을 관리하나요? 다른 Claude Code 창과 설정 편집기를 닫으셨나요?”

관리형 설정, 다른 창에서 편집 중인 경우, 등록 전 미연결 상태에서는 중단하세요. **Git Bash 설치 여부와 두 exe 위치는 에이전트가 확인합니다. 되돌릴 때 셸과 등록 전 상태줄 유무는 스크립트가 판정합니다. 사용자에게 묻지 마세요.**

**2. 확인합니다.** Claude Code와 같은 사용자·환경에서 `CLAUDE_CONFIG_DIR` 또는 기본 홈의 `.claude`를 씁니다. 대상이 불명확하거나 공유·동기화·링크 폴더이면 멈추세요. 기존 로컬 NTFS 개인 폴더만 지원합니다.

PowerShell과 Git Bash에서 예시의 절대 경로를 실제 스크립트 경로로 바꾸고 **요청한 동작 한 줄만** 실행하세요. 두 exe는 저장소의 `src-tauri/target/release`가 기본입니다. 다른 위치라면 매번 `-BinDir 'D:/Apps/tokusa'`를 덧붙이세요. 경로의 작은따옴표는 PowerShell에서 `''`, Git Bash에서 `'\''`로 씁니다.

등록은 [상태줄 실행 셸](https://code.claude.com/docs/en/statusline#windows-configuration)에 맞춰 Git Bash가 설치돼 있으면 `bash`, 없으면 `ps`를 지정합니다.

```text
powershell.exe -NoProfile -NonInteractive -ExecutionPolicy RemoteSigned -File 'C:/work/tokusa/scripts/claude-statusline.ps1' -Action add -Shell bash -Step check
```

되돌리기는 등록한 위치에서 모든 단계에 `-Shell`을 생략합니다.

```text
powershell.exe -NoProfile -NonInteractive -ExecutionPolicy RemoteSigned -File 'C:/work/tokusa/scripts/claude-statusline.ps1' -Action undo -Step check
```

**3. 백업합니다.** 확인 결과와 사용자 설명이 맞으면 방금 쓴 명령의 `-Step check` 부분만 아래 첫 줄로 바꾸세요. `CODE`에는 확인 결과 끝의 대문자 16진수 64자를 넣습니다. 나머지 두 줄은 다음 단계에서 각각 사용합니다.

```text
-Step backup -Id 'CODE'
-Step apply -Id 'CODE'
-Step verify -Id 'CODE'
```

등록은 `settings.json.tokusa-ai.before`에 원본을 남깁니다. 원래 파일이 없으면 0바이트입니다. 복원은 현재 설정을 `settings.json.tokusa-ai.undo`에 따로 보관합니다. 공유하지 마세요. 백업은 기본적으로 설정 폴더의 권한을 물려받으므로 `settings.json`만 접근 권한을 좁혀 두었다면 백업 권한도 확인하세요.

**4. 적용 직전 승인을 받습니다.** 확인과 백업이 같은 코드로 성공하면 결과에 나온 셸과 변경 범위를 알리세요. 단독은 상태줄 추가, 함께 쓰기는 명령만 감싸기, 복원은 추가 항목 제거 또는 기존 명령 복구입니다. 등록 시 앱 종료 중에도 사용률과 시각이 기록될 수 있습니다. 함께 쓰면 기존 프로그램이 입력 전체를 받으며 5초 내에 끝나야 합니다. 보조 파일이 사라지면 기존 출력도 사라집니다.

“백업을 마쳤습니다. 변경 직후 상태줄 명령이 실행될 수 있습니다. 지금 적용할까요?”라고 묻고 명시적 승인을 기다리세요. 거절하면 백업만 남깁니다.

**5. 적용하고 검증합니다.** 승인 뒤 `apply`를 한 번 실행하고 성공할 때만 `verify`를 따로 실행하세요. 검증 뒤 “설정 파일에서 변경을 확인했습니다. 실행 결과는 아직 확인하지 않았습니다.”라고 알리세요. 사용자가 다음 Claude Code 세션에서 응답을 받은 뒤 상태줄과 tokusa를 확인하도록 안내하세요. 에이전트가 직접 앱·기존 명령·모델을 실행하거나 수치가 없다고 재등록하지 마세요.

## 결과 분류표

| 결과 | 의미와 조치 |
|---|---|
| `OK` | 종료 코드 0, 한 줄의 동작·셸·단계·원본 상태(`FILE` 또는 `ABSENT`)·종류·확인 코드를 대조합니다. 단계 외에는 같아야 합니다. `NEW`는 단독, `EXE`·`CMD`는 인자 없는 기존 프로그램, `EXE --compact`는 고정 인자 하나입니다. |
| `STOP EXISTS` | 기존 백업·임시 파일을 지우거나 덮어쓰지 마세요. 복원을 마친 사용자는 원래 상태줄 확인 후 백업을 직접 다른 안전한 곳에 보관하고 다시 시작할 수 있습니다. 임시 파일은 이전 작업부터 확인하세요. |
| `STOP NOT_OURS` | 등록한 명령과 일치하지 않습니다. 자동 복원을 멈추세요. 사용자는 [사람용 5단계](claude-statusline.md#5-되돌린-뒤-연결-끄기)를 참고해 직접 고칠 수 있습니다. 이때 비교할 등록 전 백업은 `settings.json.tokusa-ai.before`입니다. 통째로 덮어쓰지 마세요. |
| `STOP MANUAL`·`ALREADY`·`EXTRA` | 셸 식·미지원 명령, 이미 등록됨, 새 상태줄에 다른 항목 추가입니다. |
| `STOP DIR`·`LINK`·`PATH`·`HELPER`·`MISSING` | 설정 폴더가 없거나 부적합한지, 링크·경로·실행 파일·백업에 문제가 있는지 확인하세요. |
| `STOP JSON`·`DUP`·`SIZE`·`DEPTH` | UTF-8 JSON 객체, 대소문자를 구분해 같은 키 중복 금지, 입력·결과 각각 최대 128 KiB, 깊이 64까지 지원합니다. |
| `STOP INPUT`·`CHANGED`·`COPY`·`PLAN`·`RECHECK`·`LOCAL` | 인자·변경 감지·복사·검증·인코딩 또는 로컬 처리 오류입니다. 파일을 보존하고 저장 성공을 단정하지 마세요. |
| `STOP ZONE` 또는 정책 차단 | 사용자가 직접 출처와 파일을 검토하고 신뢰할 때만 파일 속성에서 차단을 해제하세요. 조직 정책은 관리자에게 문의하세요. 에이전트는 차단을 풀거나 정책을 바꾸지 않습니다. |

## 되돌리기

등록을 마치면 **맨 위 되돌리기 요청문을 문서 이름까지 글자 그대로** 사용자에게 전달하세요. 등록 백업을 보관하고 실행 파일을 옮기거나 삭제하기 전에 복원하세요. 함께 쓰는 동안 바꾼 `padding` 등은 유지합니다. 원래 설정 파일이 없고 추가 설정도 없으면 `{}`가 남습니다.

사용자가 원래 상태줄이 돌아왔거나 추가한 표시가 사라졌는지 확인한 뒤 tokusa에서 Claude 연결을 끕니다. 숨김·앱 종료만으로는 기록이 멈추지 않습니다. 재등록 전에 사용자가 `.tokusa-ai.before`와 `.tokusa-ai.undo`를 직접 다른 안전한 곳에 보관하세요. 사람용으로 복원했다면 `.tokusa.bak`도 마찬가지입니다.
