# Drives a real deej-debug.exe through a virtual COM port pair and a virtual sound card.
# Changes volumes and the default output device: meant for the throwaway machines of the "devices" CI job.
param(
    [Parameter(Mandatory)] [string]$Exe,
    [Parameter(Mandatory)] [string]$DeejPort,  # deej opens this one
    [Parameter(Mandatory)] [string]$BoardPort  # and we play the board on this one
)
$ErrorActionPreference = 'Stop'

$dir = Join-Path $env:TEMP 'deej-device-test'
Remove-Item $dir -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory $dir | Out-Null
$log = "$dir\deej.log"
$script:failures = 0

function Write-Config([string]$comPort, [string]$extra) {
    @"
slider_mapping:
  0: master
  1: powershell.exe
  2: mic
  3: deej.unmapped
com_port: $comPort
baud_rate: 9600
$extra
"@ | Set-Content "$dir\config.yaml" -Encoding ascii
}

function Send([string]$frame) {
    $script:board.Write("$frame`r`n")
}

function Read-Log {
    if (-not (Test-Path $log)) { return '' }
    $stream = [IO.File]::Open($log, 'Open', 'Read', 'ReadWrite')
    try { [IO.StreamReader]::new($stream).ReadToEnd() -replace '\x1b\[\d+m', '' } finally { $stream.Dispose() }
}

# Waits for a new log line that matches, counting from the previous match.
$script:position = 0
function Expect([string]$what, [string]$pattern, [int]$seconds = 10) {
    $deadline = (Get-Date).AddSeconds($seconds)
    do {
        $match = [regex]::new($pattern).Match((Read-Log), $script:position)
        if ($match.Success) {
            $script:position = $match.Index
            Write-Host "ok   $what"
            return
        }
        Start-Sleep -Milliseconds 100
    } while ((Get-Date) -lt $deadline)
    Write-Host "FAIL $what (no '$pattern')"
    $script:failures++
}

function Open-Board {
    $script:board = [IO.Ports.SerialPort]::new($BoardPort, 9600)
    $script:board.WriteTimeout = 2000
    $script:board.Open()
}

# An application with an audio session: Windows PowerShell playing a second of silence over and over.
$rate = 44100
$wav = [IO.BinaryWriter]::new([IO.File]::Create("$dir\silence.wav"))
$wav.Write([Text.Encoding]::ASCII.GetBytes('RIFF')); $wav.Write([int](36 + $rate * 2))
$wav.Write([Text.Encoding]::ASCII.GetBytes('WAVEfmt ')); $wav.Write([int]16); $wav.Write([int16]1); $wav.Write([int16]1)
$wav.Write([int]$rate); $wav.Write([int]($rate * 2)); $wav.Write([int16]2); $wav.Write([int16]16)
$wav.Write([Text.Encoding]::ASCII.GetBytes('data')); $wav.Write([int]($rate * 2)); $wav.Write([byte[]]::new($rate * 2))
$wav.Close()
$player = Start-Process powershell -PassThru -WindowStyle Hidden -ArgumentList '-NoProfile', '-Command',
    "`$p = [Media.SoundPlayer]::new('$dir\silence.wav'); `$p.PlayLooping(); Start-Sleep 300"
Start-Sleep 3

$outputs = @(Get-PnpDevice -Class AudioEndpoint -Status OK | Where-Object InstanceId -like '*{0.0.0.*' | ForEach-Object FriendlyName)
Write-Host "Outputs: $($outputs -join ', ')"

$env:DEEJ_NO_TRAY_ICON = '1'
$deej = $null
try {
    Open-Board
    Write-Config $DeejPort ''
    $deej = Start-Process $Exe -ArgumentList '-v' -WorkingDirectory $dir -RedirectStandardError $log -PassThru
    $null = $deej.Handle # otherwise ExitCode stays empty
    Expect 'connects' "deej\.serial\.$($DeejPort.ToLower())\s+Connected"

    Send '512|256|768|100'
    Expect 'finds the sliders' 'Detected sliders\s+\{"amount": 4\}'
    Expect 'sets master' 'deej\.sessions\.master\s+Adjusting session volume\s+\{"to": 0\.5\}'
    Expect 'sets an application' 'deej\.sessions\.powershell\s+Adjusting session volume\s+\{"to": 0\.25\}'
    Expect 'sets the microphone' 'deej\.sessions\.mic\s+Adjusting session volume\s+\{"to": 0\.75\}'

    $script:board.Write('1023|2'); Start-Sleep -Milliseconds 300; Send '56|768|100'
    Expect 'joins a split frame' 'deej\.sessions\.master\s+Adjusting session volume\s+\{"to": 1\}'

    # Half a minute of frames like a real board sends them, with idle gaps in between.
    $before = $deej.HandleCount
    $until = (Get-Date).AddSeconds(30)
    for ($i = 0; (Get-Date) -lt $until; $i++) {
        Send "$(($i * 40) % 1024)|256|768|100"
        Start-Sleep -Milliseconds $(if ($i % 50) { 10 } else { 500 })
    }
    $deej.Refresh()
    Write-Host "$i frames, handles $before -> $($deej.HandleCount)"
    if ($deej.HandleCount -gt $before + 20) {
        Write-Host 'FAIL handles keep growing'
        $script:failures++
    }
    # The loop may have ended near the value we are about to check, which deej would then skip.
    Send '1023|256|768|100'
    Start-Sleep 1
    $script:position = (Read-Log).Length
    Send '512|256|768|100'
    Expect 'still follows the sliders' '"to": 0\.5\}'

    Write-Config $DeejPort 'invert_sliders: true'
    Expect 'reloads the config' 'Reloaded config successfully'
    Start-Sleep 1
    Send '256|256|768|100'
    Expect 'inverts' 'deej\.sessions\.master\s+Adjusting session volume\s+\{"to": 0\.75\}'

    if ($outputs.Count -ge 2) {
        $switch = "audio_switch:`n  slider: 0`n  high_device: $($outputs[0])`n  low_device: $($outputs[1])`n  notify: true"
        Write-Config $DeejPort $switch
        Expect 'reloads the audio switch' 'Reloaded config successfully'
        Start-Sleep 1
        Send '1023|256|768|100'; Start-Sleep 2; Send '0|256|768|100'; Start-Sleep 2; Send '1023|256|768|100'
        Expect 'switches the output to low' 'Switched default audio output device\s+\{"device": ".*", "zone": "low"\}'
        Expect 'switches the output to high' 'Switched default audio output device\s+\{"device": ".*", "zone": "high"\}'
        Expect 'scans again' 'Got all audio sessions successfully'
    } else {
        Write-Host 'skip the audio switch, it needs two outputs'
    }

    # Another program holding the port at startup: deej gives up after three tries.
    $second = Start-Process $Exe -WorkingDirectory $dir -RedirectStandardError "$dir\second.log" -PassThru
    $null = $second.Handle
    if ($second.WaitForExit(20000) -and $second.ExitCode -eq 0 -and (Select-String 'Serial port seems busy' "$dir\second.log" -Quiet)) {
        Write-Host 'ok   a second deej finds the port busy and quits'
    } else {
        Write-Host 'FAIL a second deej should find the port busy and quit'
        Get-Content "$dir\second.log"
        $script:failures++
    }

    Write-Config 'COM250' ''
    Expect 'closes the port for a missing one' 'will keep retrying in the background'
    Write-Config $DeejPort ''
    Expect 'comes back to the first port' 'Connected'
    if ($deej.HasExited) {
        Write-Host "FAIL deej exited with $($deej.ExitCode)"
        $script:failures++
    }
} finally {
    if ($deej -and -not $deej.HasExited) { $deej.Kill() }
    $player.Kill()
    if ($script:board) { $script:board.Dispose() }
    Write-Host '--- deej log without the serial lines'
    (Read-Log) -split "`r?`n" | Where-Object { $_ -notmatch 'Read new line|Slider moved|Adjusting session volume' } | Select-Object -First 250 | Write-Host
}
if ($script:failures) { throw "$($script:failures) checks failed" }
