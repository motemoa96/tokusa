param(
    [string]$Action,
    [string]$Shell,
    [string]$Step,
    [string]$Id = "-",
    [string]$BinDir = ""
)
$op = $Action
$sh = $Shell
$ErrorActionPreference = "Stop"
$WarningPreference = "SilentlyContinue"
function Stop-Plan($reason) { $ctx.reason = $reason; throw "STOP" }
function Finger([byte[]]$bytes) {
    $hash = [Security.Cryptography.SHA256]::Create()
    try { [BitConverter]::ToString($hash.ComputeHash($bytes)).Replace("-","") }
    finally { $hash.Dispose() }
}
function Plain($file) {
    if (!(Test-Path -LiteralPath $file -ErrorAction Stop)) { return $false }
    $i = Get-Item -Force -LiteralPath $file -ErrorAction Stop
    if ($i.PSIsContainer -or ($i.Attributes -band 1024) -or $i.LinkType) { Stop-Plan "LINK" }
    return $true
}
function Program($file) {
    if (!(Test-Path -LiteralPath $file -ErrorAction Stop)) { return $false }
    $i = Get-Item -Force -LiteralPath $file -ErrorAction Stop
    if ($i.PSIsContainer -or ($i.Attributes -band 1024)) { Stop-Plan "LINK" }
    return $true
}
function Bytes($file) {
    if (!(Plain $file)) { Stop-Plan "MISSING" }
    if ([IO.FileInfo]::new($file).Length -gt 131072) { Stop-Plan "SIZE" }
    $data = [IO.File]::ReadAllBytes($file)
    if ($data.Length -gt 131072) { Stop-Plan "SIZE" }
    return ,$data
}
function Save-New($file,[byte[]]$bytes) {
    $s = [IO.File]::Open($file,[IO.FileMode]::CreateNew)
    try { $s.Write($bytes,0,$bytes.Length); $s.Flush($true) }
    finally { $s.Dispose() }
    if ((Finger (Bytes $file)) -cne (Finger $bytes)) { Stop-Plan "COPY" }
}
function Take-Token {
    $m = $rx.Match($t,$pos.i)
    if (!$m.Success) { Stop-Plan "JSON" }
    $pos.i = $m.Index + $m.Length
    return $m.Groups[1]
}
function Decode-Key($word) {
    if (!$word.StartsWith($dq)) { Stop-Plan "JSON" }
    return [regex]::Unescape($word.Substring(1,$word.Length-2))
}
function Read-Node($token,$depth) {
    if ($depth -gt 64) { Stop-Plan "DEPTH" }
    $a = $token.Index
    $v = $token.Value
    $map = $null
    if ($v -eq "{" -or $v -eq "[") {
        $obj = $v -eq "{"
        $end = if ($obj) { "}" } else { "]" }
        if ($obj) { $map = [Collections.Hashtable]::new([StringComparer]::Ordinal) }
        $next = Take-Token
        if ($next.Value -ne $end) {
            while ($true) {
                if ($obj) {
                    $key = Decode-Key $next.Value
                    if ($map.ContainsKey($key)) { Stop-Plan "DUP" }
                    if ((Take-Token).Value -ne ":") { Stop-Plan "JSON" }
                    $item = Read-Node (Take-Token) ($depth+1)
                    $item.start = $next.Index
                    $item.key = $key
                    $map[$key] = $item
                } else { $null = Read-Node $next ($depth+1) }
                $sep = (Take-Token).Value
                if ($sep -eq $end) { break }
                if ($sep -ne ",") { Stop-Plan "JSON" }
                $next = Take-Token
            }
        }
    } elseif ($v -in "}","]",":",",") { Stop-Plan "JSON" }
    return @{a=$a; z=$pos.i; m=$map; start=$a; key=$null}
}
function Scan($t) {
    $pos = @{i=0}
    if ($t.Length -and $t[0] -eq [char]65279) { $pos.i = 1 }
    $root = Read-Node (Take-Token) 0
    if ($null -eq $root.m -or $t.Substring($pos.i) -match "[^ \r\n\t]") { Stop-Plan "JSON" }
    $line = $root.m["statusLine"]
    $raw = $null
    if ($line) {
        if ($line.key -cne "statusLine") { Stop-Plan "JSON" }
        $raw = $t.Substring($line.a,$line.z-$line.a)
    }
    return @{root=$root; line=$line; raw=$raw}
}
function Quote-Word($s) {
    if ($s -match "[\x00-\x1f\u2018-\u201f]") { Stop-Plan "PATH" }
    $esc = if ($sh -eq "bash") { $q+"\"+$q+$q } else { $q+$q }
    return $q+$s.Replace($q,$esc)+$q
}
function Command-Node($text,$line,$reason) {
    if (!$line -or !$line.m) { Stop-Plan $reason }
    $u = $line.m["type"]
    $v = $line.m["command"]
    if (!$u -or !$v -or $u.key -cne "type" -or $v.key -cne "command") { Stop-Plan $reason }
    $type = Decode-Key $text.Substring($u.a,$u.z-$u.a)
    if (![string]::Equals($type,"command",[StringComparison]::Ordinal)) { Stop-Plan $reason }
    return $v
}
function Build($before,$original) {
    $x = Scan $before
    $y = $x
    if ($op -eq "undo") {
        $live = Command-Node $before $x.line "NOT_OURS"
        $actual = Decode-Key $before.Substring($live.a,$live.z-$live.a)
        $sh = if ($actual.StartsWith("& ",[StringComparison]::Ordinal)) { "ps" } else { "bash" }
        $y = Scan $original
    }
    $prefix = if ($sh -eq "ps") { "& " } else { "" }
    $cmd = $prefix + (Quote-Word $exe)
    $kind = "NEW"
    if ($y.line) {
        $v = Command-Node $original $y.line "MANUAL"
        $old = Decode-Key $original.Substring($v.a,$v.z-$v.a)
        if ($old -match "tokusa-statusline") { Stop-Plan "ALREADY" }
        if (!$old.StartsWith($prefix,[StringComparison]::Ordinal) -or
            ($sh -eq "bash" -and $old.StartsWith("& ",[StringComparison]::Ordinal))) {
            if ($op -eq "undo") { Stop-Plan "NOT_OURS" }
            Stop-Plan "MANUAL"
        }
        $name = $old.Substring($prefix.Length)
        $arg = ""
        if ($name.EndsWith(" --compact")) { $arg = " --compact"; $name = $name.Substring(0,$name.Length-10) }
        if ($name.Length -ge 2 -and $name.StartsWith($q) -and $name.EndsWith($q)) {
            $name = $name.Substring(1,$name.Length-2)
        } elseif ($name.Contains(" ")) { Stop-Plan "MANUAL" }
        if ($name -notmatch "\A[A-Za-z]:/[A-Za-z0-9\uAC00-\uD7A3._ /-]+\.(exe|cmd)\z" -or
            [IO.Path]::GetFullPath($name).Replace("\","/") -cne $name) { Stop-Plan "MANUAL" }
        $ext = [IO.Path]::GetExtension($name).Substring(1).ToLowerInvariant()
        if (($arg -and $ext -ne "exe") -or !(Program $name)) { Stop-Plan "MANUAL" }
        $kind = $ext.ToUpperInvariant()+$arg
        $cmd += " --wrap-"+$ext+" "+(Quote-Word $name)+" --"+$arg
    }
    if ($op -eq "add") {
        $str = $null
        $str = ConvertTo-Json -InputObject $cmd -Compress -ErrorAction Stop
        if (!$str) { Stop-Plan "JSON" }
        if ($y.line) {
            $out = $before.Substring(0,$v.a)+$str+$before.Substring($v.z)
            $expected = $original.Substring($y.line.a,$v.a-$y.line.a)+$str+$original.Substring($v.z,$y.line.z-$v.z)
        } else {
            $expected = "{`"type`":`"command`",`"command`":"+$str+"}"
            $ins = "`"statusLine`":"+$expected
            if ($x.root.m.get_Count()) { $ins += "," }
            $out = $before.Insert(($x.root.a+1),$ins)
        }
    } else {
        if (![string]::Equals($actual,$cmd,[StringComparison]::Ordinal)) { Stop-Plan "NOT_OURS" }
        if ($y.line) {
            $priorText = $original.Substring($v.a,$v.z-$v.a)
            $out = $before.Substring(0,$live.a)+$priorText+$before.Substring($live.z)
            $expected = $before.Substring($x.line.a,$live.a-$x.line.a)+$priorText+$before.Substring($live.z,$x.line.z-$live.z)
        } else {
            if ($x.line.m.get_Count() -ne 2) { Stop-Plan "EXTRA" }
            $expected = $null
            $a = $x.line.start; $b = $x.line.z
            $out = $before.Remove($a,($b-$a))
            if ($x.root.m.get_Count() -gt 1) {
                $k = if ($before.Substring($b) -match "^[ \t\r\n]*,") { $out.IndexOf(",",$a) } else { $out.LastIndexOf(",",$a) }
                $out = $out.Remove($k,1)
            }
        }
    }
    if (![string]::Equals((Scan $out).raw,$expected,[StringComparison]::Ordinal)) { Stop-Plan "PLAN" }
    return @{out=$out;kind=$kind;shell=$sh}
}
$ctx = @{reason="LOCAL"}
try {
    if ($args.Count -or !$PSCommandPath -or !$PSScriptRoot) { Stop-Plan "INPUT" }
    $streams = Get-Item -LiteralPath $PSCommandPath -Stream * -ErrorAction Stop
    if ($streams.Stream -contains "Zone.Identifier") { Stop-Plan "ZONE" }
    if ($PSVersionTable.PSVersion.Major -ne 5 -or $PSVersionTable.PSVersion.Minor -ne 1 -or
        $op -cnotin "add","undo" -or
        ($op -eq "add" -and $sh -cnotin "bash","ps") -or
        ($op -eq "undo" -and $PSBoundParameters.ContainsKey("Shell")) -or
        $step -cnotin "check","backup","apply","verify") { Stop-Plan "INPUT" }
    if (($step -eq "check" -and $Id -cne "-") -or
        ($step -ne "check" -and $Id -cnotmatch "\A[0-9A-F]{64}\z")) { Stop-Plan "INPUT" }
    $q = [string][char]39; $dq = [string][char]34
    $utf = [Text.UTF8Encoding]::new($false,$true)
    $rx = [regex]::new("\G[ \t\r\n]*(\x22(?:[^\x22\\\x00-\x1f]|\\(?:[\x22\\/bfnrt]|u[0-9a-fA-F]{4}))*\x22|[{}\[\],:]|true|false|null|-?(?:0|[1-9][0-9]*)(?:\.[0-9]+)?(?:[Ee][+-]?[0-9]+)?)")
    $dir = $env:CLAUDE_CONFIG_DIR
    if (!$dir) { $dir = Join-Path $HOME ".claude" }
    if ($dir -notmatch "^[a-z]:[\\/]" -or $dir -match "[\x00-\x1f]") { Stop-Plan "DIR" }
    $dir = [IO.Path]::GetFullPath($dir)
    if (!(Test-Path -LiteralPath $dir -PathType Container -ErrorAction Stop)) { Stop-Plan "DIR" }
    $di = Get-Item -Force -LiteralPath $dir -ErrorAction Stop
    if (!$di.PSIsContainer -or ($di.Attributes -band 1024)) { Stop-Plan "DIR" }
    $file = [IO.Path]::Combine($dir,"settings.json")
    if (!$BinDir) { $BinDir = [IO.Path]::Combine($PSScriptRoot,"..\src-tauri\target\release") }
    if ($BinDir -notmatch "^[a-z]:[\\/]" -or $BinDir -match "[\x00-\x1f]") { Stop-Plan "PATH" }
    $base = [IO.Path]::GetFullPath($BinDir)
    $exe = [IO.Path]::Combine($base,"tokusa-statusline.exe").Replace("\","/")
    $undo = $op -eq "undo"
    if (!$undo) {
        if (!(Program $exe) -or !(Program ([IO.Path]::Combine($base,"tokusa.exe")))) { Stop-Plan "HELPER" }
    }
    $orig = $file+".tokusa-ai.before"
    $rev = $file+".tokusa-ai.undo"
    $tmp = $file+".tokusa-ai.tmp"
    $bak = if ($undo) { $rev } else { $orig }
    $prepared = $step -in "apply","verify"
    if ((Plain $tmp) -or (Plain ($file+".tokusa.bak")) -or
        (!$undo -and (Plain $rev)) -or (!$prepared -and (Plain $bak))) { Stop-Plan "EXISTS" }
    $exists = Plain $file
    [byte[]]$now = @()
    if ($exists) {
        $now = Bytes $file
        if (!$now.Length) { Stop-Plan "JSON" }
    }
    [byte[]]$image = $now
    if ($prepared) { $image = Bytes $bak }
    if ($undo -and !$image.Length) { Stop-Plan "NOT_OURS" }
    $before = if ($image.Length) { $utf.GetString($image) } else { "{}" }
    $original = $before
    $priorHash = "-"
    if ($undo) {
        $prior = Bytes $orig
        $priorHash = Finger $prior
        $original = if ($prior.Length) { $utf.GetString($prior) } else { "{}" }
    }
    $plan = Build $before $original
    $sh = $plan.shell
    $result = $utf.GetBytes($plan.out)
    if ($result.Length -gt 131072) { Stop-Plan "SIZE" }
    $source = Finger $image
    $target = Finger $result
    $tag = Finger ($utf.GetBytes((@($op,$sh,$file,$exe,$source,$target,$priorHash) -join [char]0)))
    if ($step -ne "check" -and $id -cne $tag) { Stop-Plan "CHANGED" }
    if ($step -eq "verify") {
        if (!$exists -or (Finger $now) -cne $target) { Stop-Plan "CHANGED" }
    } else {
        if ((Finger $now) -cne $source) { Stop-Plan "CHANGED" }
    }
    if ($step -eq "backup") {
        Save-New $bak $image
        if ($exists) {
            if ((Finger (Bytes $file)) -cne $source) { Stop-Plan "CHANGED" }
        } elseif (Plain $file) { Stop-Plan "CHANGED" }
    }
    if ($step -eq "apply") {
        Save-New $tmp $result
        if ((Finger (Bytes $bak)) -cne $source) { Stop-Plan "CHANGED" }
        if ($undo -and (Finger (Bytes $orig)) -cne $priorHash) { Stop-Plan "CHANGED" }
        if ($image.Length) {
            if ((Finger (Bytes $file)) -cne $source) { Stop-Plan "CHANGED" }
            [IO.File]::Replace($tmp,$file,[NullString]::Value)
        } else { [IO.File]::Move($tmp,$file) }
        if ((Finger (Bytes $file)) -cne $target) { Stop-Plan "RECHECK" }
    }
    $state = if ($image.Length) { "FILE" } else { "ABSENT" }
    "OK $op $sh $step $state $($plan.kind) $tag"
} catch {
    "STOP "+$ctx.reason
    exit 1
}
