# Claude 상태줄 등록과 되돌리기

[README로 돌아가기](../README.md#claude-상태줄-등록과-되돌리기) · [AI 에이전트에게 맡기기](claude-statusline-ai.md)

tokusa의 Claude 연결 방식에서 ‘상태줄’을 선택했을 때 쓰는 안내입니다. CLI 조회에는 등록하지 마세요. 이미 등록했다면 전환 전 원래 상태줄로 되돌리세요. 이 문서로 등록했다면 [5단계](#5-되돌린-뒤-연결-끄기)에서 되돌리세요. AI용 문서로 등록했다면 그 문서의 되돌리기 요청문을 사용하세요.

- 단독으로 등록하면 상태줄에 `5h 25% · 7d 50%`처럼 표시되고, 받은 값이 없으면 `—`가 표시됩니다.
- `.sh`나 `.ps1`로 만든 상태줄과 함께 쓰려면 `bash.exe`나 `powershell.exe`를 기존 실행 파일로 지정하고 스크립트를 인자로 넘기세요.
- 5초 안에 끝나지 않는 상태줄은 지원하지 않습니다. 그때는 tokusa가 그 명령을 끝냅니다.
- `tokusa-statusline.exe`가 없으면 함께 쓰던 상태줄도 나오지 않습니다.

tokusa에서 Claude를 연결한 뒤 1~4단계를 진행하세요. **처음 등록한다면 3단계에서 ‘기존 상태줄과 함께 쓰기’는 건너뛰세요.** 이미 tokusa를 등록했다면 4단계의 수신 안내만 확인하세요. 되돌릴 때는 5단계부터 시작합니다.

tokusa는 Claude Code 설정을 열거나 바꾸지 않습니다. Claude Code와 설정을 다시 쓰는 앱을 닫으세요. 회사가 관리하는 설정이거나 대상 파일이 확실하지 않으면 변경하지 마세요.

**붙여넣기**　새 Windows PowerShell 5.1 창 하나를 일반 권한으로 열고 계속 그 창을 쓰세요. 코드 블록 하나씩 첫 `. {`부터 마지막 `}`까지 복사하세요. 여러 블록이나 답을 섞지 마세요. 붙여넣고 마지막 `}` 뒤에 커서가 있으면 Enter를 누르세요. `>>`만 남으면 빈 줄에서 Enter를 한 번 더 누르세요. 질문이 표시된 뒤에만 한 항목씩 답하세요. 오류·취소가 나오면 다음 블록을 실행하지 마세요.

### 1. 설정 파일부터 백업하기

기본 폴더는 `~/.claude`입니다. `CLAUDE_CONFIG_DIR`을 쓰면 Claude Code를 시작할 때와 같은 로컬 절대 경로를 이 창에서도 사용하세요. 다른 셸이나 별칭에만 지정했다면 특히 주의하세요. 표시된 경로가 맞고 일반 파일을 대상으로 할 때만 `YES`를 입력하세요.

```powershell
. {
    $tkReady = $tkChecked = $false
    $tkFile = $tkBackup = $tkCommand = $tkBase = $null
    $tkDir = if ($env:CLAUDE_CONFIG_DIR) { $env:CLAUDE_CONFIG_DIR } else { Join-Path $HOME '.claude' }
    if ($tkDir -notmatch '^[A-Za-z]:[\\/]') { throw '로컬 절대 경로를 확인하세요.' }
    $tkFile = [IO.Path]::Combine($tkDir, 'settings.json')
    $tkBackup = $tkFile + '.tokusa.bak'
    if ((Read-Host "백업 대상 $tkFile 확인 후 YES 입력") -ne 'YES') { throw '취소했습니다.' }
    try {
        if (Test-Path -LiteralPath $tkBackup -ErrorAction Stop) { throw '이미 있는 백업' }
        $tkNew = -not (Test-Path -LiteralPath $tkFile -ErrorAction Stop)
        if ($tkNew) {
            '기존 설정 파일 없음. 이 사실을 기록해 두세요.'
        } else {
            [IO.File]::Copy($tkFile, $tkBackup, $false)
            if ((Get-FileHash -LiteralPath $tkFile -ErrorAction Stop).Hash -ne
                (Get-FileHash -LiteralPath $tkBackup -ErrorAction Stop).Hash) { throw '백업 불일치' }
            '백업 완료'
        }
        $tkReady = $true
    } catch { throw '중단했습니다. 기존 백업과 폴더 권한을 확인하세요.' }
}
```

‘백업 완료’ 또는 ‘기존 설정 파일 없음’일 때만 계속하세요. `settings.json.tokusa.bak`이 이미 있으면 덮어쓰지 마세요. 이전 등록을 되돌리려면 5단계로 가세요. 새 백업이 필요하면 기존 백업을 안전한 다른 이름으로 보관한 뒤 1단계부터 다시 시작하세요. 개인 설정이 담긴 파일은 공유하거나 저장소에 넣지 마세요. 백업은 기본적으로 설정 폴더의 권한을 물려받으므로 `settings.json`만 접근 권한을 좁혀 두었다면 백업 권한도 확인하세요.

### 2. 지금 쓰는 statusLine 확인하기

```powershell
. {
    $tkChecked = $false
    $tkCommand = $tkBase = $null
    if (-not $tkReady) { throw '먼저 1단계를 완료하세요.' }
    if ($tkNew) { '새 파일에 단독 등록' } else { & "$env:SystemRoot\System32\notepad.exe" $tkFile }
    $tkChecked = $true
}
```

기존 파일은 메모장에서 최상위 `"statusLine"`을 찾아보고 저장하지 않고 닫으세요. 설정이나 기존 명령을 채팅·이슈에 붙여 넣지 마세요.

- **없음**　새 파일이거나 상태줄을 쓰지 않으면 3단계에서 `new`를 고르세요.
- **있음**　기존 `type`이 `command`이고 실행 파일과 고정 인자를 정확히 알고 있다면 `wrap`을 고르세요. 이미 tokusa를 쓰고 있다면 다시 감싸지 마세요.
- **중단**　상태줄이 보이는데 이 파일에는 없거나 Orca 등 다른 앱이 관리하면 그대로 두세요. 셸 식·파이프·리디렉션·환경 변수·비밀 인자가 들어 있는 경우에도 변경하지 마세요.

### 3. 등록할 한 줄 만들기

`tokusa.exe`와 같은 폴더에 있는 `tokusa-statusline.exe`의 전체 경로를 한 번 입력하세요. 없으면 먼저 두 실행 파일을 빌드해 같은 폴더에 두세요. 공백·한글·작은따옴표가 있어도 바깥 따옴표는 붙이지 마세요.

Claude Code가 Git Bash를 사용할 수 있으면 `bash`, Git Bash가 없으면 `ps`를 고릅니다. 이는 상태줄을 실행하는 셸입니다. 아래 블록은 어느 쪽이든 PowerShell에서 실행하세요.

```powershell
. {
    $tkCommand = $tkBase = $tkMode = $tkJson = $null
    if (-not $tkReady -or -not $tkChecked) { throw '먼저 1단계와 2단계를 완료하세요.' }
    $tkExe = Read-Host 'tokusa-statusline.exe 전체 경로'
    $tkShell = Read-Host '상태줄 실행 셸 (bash 또는 ps)'
    $tkMode = Read-Host '기존 상태줄 없음 (new) 또는 함께 쓰기 (wrap)'
    if ($tkShell -notin 'bash','ps' -or $tkMode -notin 'new','wrap') { throw '선택을 확인하세요.' }
    if ($tkNew -and $tkMode -eq 'wrap') { throw '기존 상태줄을 먼저 확인하세요.' }
    $tkQuote = {
        param([string]$word)
        if ($word -match '[\x00-\x1f\u2018-\u201f]') { throw '지원하지 않는 문자입니다.' }
        if ($tkShell -eq 'bash') { return "'" + $word.Replace("'", "'\''") + "'" }
        return "'" + $word.Replace("'", "''") + "'"
    }
    $tkLocalFile = {
        param([string]$path)
        if ($path -notmatch '^[A-Za-z]:[\\/]' -or -not [IO.File]::Exists($path)) {
            throw '로컬 파일의 전체 경로를 확인하세요.'
        }
        return [IO.Path]::GetFullPath($path).Replace('\','/')
    }
    $tkExe = & $tkLocalFile $tkExe
    if ([IO.Path]::GetFileName($tkExe) -ne 'tokusa-statusline.exe') { throw '보조 파일을 확인하세요.' }
    $tkBase = & $tkQuote $tkExe
    if ($tkShell -eq 'ps') { $tkBase = '& ' + $tkBase }
    if ($tkMode -eq 'new') {
        $tkJson = ConvertTo-Json -InputObject $tkBase -Compress -ErrorAction Stop
        if (-not $tkJson) { throw '등록할 명령을 만들지 못했습니다.' }
        $tkCommand = $tkBase
        '단독 등록 준비 완료'
    } else { '아래 기존 상태줄과 함께 쓰기를 펼치세요.' }
}
```

**`new`를 골랐다면** 바로 **설정에 붙여 넣기**로 가세요.

<details>
<summary>기존 상태줄과 함께 쓰기 · wrap을 고른 경우만</summary>

기존 로컬 exe 또는 cmd 파일 경로와 고정 인자를 따로 입력하세요. 인자는 한 번에 하나씩 입력하고 마지막에 빈 줄에서 Enter를 누르세요. 빈 문자열 인자가 있거나 셸에 따라 인자의 의미가 바뀌면 중단하고 원래 설정을 유지하세요. cmd 파일에는 인자가 큰따옴표로 감싸여 전달됩니다. 파일 안에서 인자를 `%~1`이 아니라 `%1`로 읽는다면 따옴표까지 값에 들어가므로 원래 설정을 유지하세요.

```powershell
. {
    if (-not $tkReady -or -not $tkChecked -or $tkMode -ne 'wrap' -or -not $tkBase -or $tkNew) {
        throw '기존 상태줄과 함께 쓰기를 선택했는지 확인하세요.'
    }
    $tkCommand = $tkJson = $null
    $tkOld = & $tkLocalFile (Read-Host '기존 exe 또는 cmd 전체 경로')
    if ($tkOld -eq $tkExe -or $tkOld -notmatch '\.(exe|cmd)$') { throw '기존 실행 파일을 확인하세요.' }
    $tkKind = [IO.Path]::GetExtension($tkOld).Substring(1).ToLowerInvariant()
    if ($tkKind -eq 'cmd' -and $tkOld -match '[%!&|<>^]') { throw '지원하지 않는 cmd 경로입니다.' }
    $tkWrapped = $tkBase + " --wrap-$tkKind " + (& $tkQuote $tkOld) + ' --'
    while ($true) {
        $tkArg = Read-Host '기존 고정 인자 하나 (끝은 Enter)'
        if ($tkArg -eq '') { break }
        if ($tkArg -match '["%!&|<>^]' -or $tkArg.EndsWith('\')) { throw '이 인자는 직접 확인이 필요합니다.' }
        $tkWrapped += ' ' + (& $tkQuote $tkArg)
    }
    $tkJson = ConvertTo-Json -InputObject $tkWrapped -Compress -ErrorAction Stop
    if (-not $tkJson) { throw '등록할 명령을 만들지 못했습니다.' }
    $tkCommand = $tkWrapped
    '함께 쓰기 준비 완료'
}
```

원래 명령과 인자는 백업에 보관됩니다.

</details>

#### 설정에 붙여 넣기

다음 블록으로 파일을 여세요. 파일이 열리면 PowerShell 창으로 돌아가 마지막에 출력된 JSON 한 줄을 복사해 메모장에 붙여 넣으세요. 터미널에서 실행하지 마세요.

```powershell
. {
    if (-not $tkReady -or -not $tkChecked -or -not $tkCommand) { throw '백업과 명령 생성을 확인하세요.' }
    & {
        $ErrorActionPreference = 'Stop'
        if ($tkNew) {
            [void][IO.Directory]::CreateDirectory($tkDir)
            $stream = [IO.File]::Open($tkFile, [IO.FileMode]::CreateNew)
            try { $stream.WriteByte(123); $stream.WriteByte(125) } finally { $stream.Dispose() }
        } elseif ((Get-FileHash -LiteralPath $tkFile -ErrorAction Stop).Hash -ne
                  (Get-FileHash -LiteralPath $tkBackup -ErrorAction Stop).Hash) {
            throw '백업 이후 설정이 바뀌었습니다. 편집을 중단하세요.'
        }
        & "$env:SystemRoot\System32\notepad.exe" $tkFile
        if ($tkMode -eq 'wrap') { $tkJson } else { '"statusLine": {"type":"command","command":' + $tkJson + '}' }
    }
}
```

- **new**　최상위 `{ }` 안에 한 줄을 넣으세요. 다른 항목과의 사이에만 쉼표 하나를 넣습니다.
- **wrap**　기존 `statusLine`의 `command` 오른쪽 문자열만 큰따옴표까지 교체하세요. 다른 옵션은 유지하세요.

Git Bash용은 `/` 경로와 셸 인용을 쓰고 PowerShell용은 앞에 `&`를 붙이며 작은따옴표를 두 번 씁니다. JSON의 따옴표와 역슬래시는 출력된 대로 두세요. 전체 파일을 PowerShell 5.1로 다시 변환하면 중첩 객체·배열·키 순서·서식·인코딩·BOM이 달라질 수 있어 명령 문자열만 변환했습니다. 기존 인코딩과 줄 끝을 유지하고 새 파일은 UTF-8(BOM 없음)으로 저장한 뒤 닫으세요.

### 4. 저장과 수신 확인하기

```powershell
. {
    if (-not $tkReady -or -not $tkCommand) { throw '같은 창에서 등록 단계를 먼저 마치세요.' }
    try {
        $tkSaved = ConvertFrom-Json -InputObject ([IO.File]::ReadAllText($tkFile)) -ErrorAction Stop
        if ($tkSaved.statusLine.type -ceq 'command' -and $tkSaved.statusLine.command -ceq $tkCommand) {
            '저장한 명령이 일치합니다.'
        } else { '명령이 다릅니다. 설정을 다시 확인하세요.' }
    } catch { '설정을 확인하지 못했습니다. 파일을 다시 확인하거나 되돌리세요.' }
    finally { $tkSaved = $null }
}
```

일치가 확인되지 않으면 Claude Code를 열기 전에 원래 설정을 복원하세요. 이 확인은 저장한 문자열만 비교합니다. PowerShell 5.1에서 읽지 못하는 주석이나 중복 키가 있으면 파일을 자동으로 고치지 마세요. Claude Code를 다시 열고 평소처럼 응답을 받은 뒤 상태줄과 tokusa를 확인하세요. 함께 쓰기에서는 기존 출력도 확인하세요. 한도 정보가 제공되지 않는 세션에서는 값이 나타나지 않을 수 있습니다. ‘지금 동기화’는 받은 값을 다시 읽으며 새 응답을 만들지 않습니다.

단독으로 등록하면 상태줄에 한도 요약이 표시됩니다. 함께 쓰면 원래 명령에 상태줄 입력 전체가 전달되며 기존 명령의 출력과 기록 방식이 유지됩니다. tokusa는 상태줄 입력에서 한도 수치와 시각만 골라 `%LOCALAPPDATA%\tokusa\claude-limits.json`에 남깁니다. tokusa를 종료해도 등록한 명령은 실행될 수 있습니다. Windows 11 한 대의 Claude Code 2.1.358에서 기존 Orca 상태줄과 함께 쓰기와 터미널 갱신을 확인했습니다. Orca 채팅에서는 상태줄 값이 갱신되지 않았습니다. Orca 재시작 후의 설정 유지와 PowerShell 상태줄 셸은 확인하지 못했습니다.

### 5. 되돌린 뒤 연결 끄기

보조 파일을 옮기거나 지우기 전에도 먼저 되돌리세요. Claude Code와 설정을 다시 쓰는 앱을 닫고, 등록할 때와 같은 환경에서 다음 명령을 실행하세요. 다른 날에 되돌릴 때는 1단계를 다시 실행하지 마세요.

```powershell
. {
    $tkReady = $tkChecked = $false
    $tkCommand = $tkBase = $tkFile = $tkBackup = $null
    $tkDir = if ($env:CLAUDE_CONFIG_DIR) { $env:CLAUDE_CONFIG_DIR } else { Join-Path $HOME '.claude' }
    if ($tkDir -notmatch '^[A-Za-z]:[\\/]') { throw '설정 폴더의 로컬 절대 경로를 확인하세요.' }
    $tkFile = [IO.Path]::Combine($tkDir, 'settings.json')
    $tkBackup = $tkFile + '.tokusa.bak'
    if ((Read-Host "복원 대상 $tkFile 확인 후 YES 입력") -eq 'YES') {
        if ([IO.File]::Exists($tkBackup)) { & "$env:SystemRoot\System32\notepad.exe" $tkBackup }
        if (-not [IO.File]::Exists($tkFile)) { throw '기존 파일이 없습니다. 복원 대상을 확인하세요.' }
        & "$env:SystemRoot\System32\notepad.exe" $tkFile
    } else { throw '취소했습니다.' }
}
```

백업은 비교용입니다. 현재 파일을 통째로 덮어쓰면 나중에 바꾼 설정도 사라집니다.

- 기존 상태줄이 있었다면 백업에서 원래 `statusLine.command` 값을 찾아 현재 파일의 해당 값만 원래대로 붙여 넣고 저장하세요. 백업을 찾지 못했거나 현재 명령을 다른 앱이 바꿨다면 추측해 덮어쓰지 마세요.
- 상태줄을 새로 넣었다면 추가한 `statusLine` 항목과 그때 넣은 쉼표만 빼고 저장하세요. 원래 설정 파일이 없었다면 `{}`만 남습니다. 추가 설정이 없는 상태이므로 그대로 두세요.

Claude Code를 다시 열어 원래 상태줄이 돌아왔거나 추가한 표시가 사라졌는지 확인한 **뒤에** tokusa에서 Claude 연결을 끄세요. 상태줄만 되돌리고 Claude 연결을 켜 두면 해당 한도가 먼저 초기화되지 않는 한 마지막 수신 후 60분까지 값이 남을 수 있습니다. 미니바만 숨겨서는 기록이 멈추지 않습니다. 연결 해제 시 tokusa는 수치 파일과 그 임시 파일을 지웁니다. 실패하면 경고가 표시되고, 설정을 정상적으로 확인할 수 있는 동안 다음 시작·설정 변경·동기화·예약 조회 때 다시 시도합니다. 경고는 파일이 정리되거나 다시 연결하면서 초기화에 성공하면 사라집니다. 이미 연결부터 껐다면 남아 있는 상태줄 명령도 되돌리세요. 설정을 신뢰할 수 없을 때는 파일을 정리하지 않습니다. 백업 파일은 본인이 관리하세요.
