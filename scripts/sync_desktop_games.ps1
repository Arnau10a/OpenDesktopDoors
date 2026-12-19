param(
    [string]$GamesFolder = "D:\Games",
    [string]$DesktopGamesDir = "C:\Users\arnau\Desktop\Games"
)

$ErrorActionPreference = "SilentlyContinue"
if (-not (Test-Path $DesktopGamesDir)) {
    New-Item -ItemType Directory -Path $DesktopGamesDir -Force | Out-Null
}

$shell = New-Object -ComObject WScript.Shell

# Collect existing targets, folder prefixes, and normalized names to prevent duplicates
$existingTargets = New-Object System.Collections.Generic.HashSet[string] ([StringComparer]::OrdinalIgnoreCase)
$existingFolders = New-Object System.Collections.Generic.HashSet[string] ([StringComparer]::OrdinalIgnoreCase)
$existingNames = New-Object System.Collections.Generic.HashSet[string] ([StringComparer]::OrdinalIgnoreCase)

function Normalize-Key([string]$s) {
    return (($s -replace '[^a-zA-Z0-9]', '').ToLowerInvariant())
}

foreach ($f in Get-ChildItem $DesktopGamesDir -File) {
    $existingNames.Add((Normalize-Key $f.BaseName)) | Out-Null
    if ($f.Extension -eq ".lnk") {
        $sc = $shell.CreateShortcut($f.FullName)
        if ($sc.TargetPath) {
            $existingTargets.Add($sc.TargetPath) | Out-Null
            if ($sc.TargetPath -like "$GamesFolder\*") {
                $rel = $sc.TargetPath.Substring($GamesFolder.Length + 1)
                $topFolder = ($rel -split '\\')[0]
                if ($topFolder) { $existingFolders.Add($topFolder) | Out-Null }
            }
        }
    } elseif ($f.Extension -eq ".url") {
        $urlLine = Get-Content $f.FullName | Where-Object { $_ -like "URL=*" } | Select-Object -First 1
        if ($urlLine) {
            $existingTargets.Add($urlLine.Substring(4).Trim()) | Out-Null
        }
    }
}

function Clean-GameName([string]$raw) {
    $s = $raw
    $s = [regex]::Replace($s, '\[[^\]]*\]', ' ')
    $s = [regex]::Replace($s, '\([^\)]*\)', ' ')
    foreach ($m in @("-SteamRIP.com", "SteamRIP.com", "SteamRIP", "_ElEnemigos", "ElEnemigos", "ElAmigos", "FitGirl", "DODI", "CODEX", "RUNE", "TENOKE", ".Build.", "Build.")) {
        $idx = $s.IndexOf($m, [StringComparison]::OrdinalIgnoreCase)
        if ($idx -gt 0) { $s = $s.Substring(0, $idx) }
    }
    $s = [regex]::Replace($s, '_b\d+$', '')
    $s = ($s -replace '[\._-]', ' ')
    $s = ($s -replace '\s+', ' ').Trim()
    if ([string]::IsNullOrWhiteSpace($s)) { return $raw }
    return $s
}

$ignoredSubstrs = @(
    "unins", "crashhandler", "crashreporter", "crashreport", "dxwebsetup",
    "dotnetfx", "vcredist", "vc_redist", "oalinst", "quicksfv", "createdump",
    "notification_helper", "dedicatedserver", "cleaner-", "prereq", "redist", "setup"
)

function Find-BestGameExe([string]$dir, [string]$cleanName) {
    $exes = Get-ChildItem $dir -Filter "*.exe" -Recurse -Depth 3 -File | Where-Object {
        $fullLower = $_.FullName.ToLowerInvariant()
        if ($fullLower -match '\\(_?commonredist|redist|directx|support)\\') { return $false }
        $nameLower = $_.Name.ToLowerInvariant()
        foreach ($ig in $ignoredSubstrs) {
            if ($nameLower.Contains($ig)) { return $false }
        }
        return $true
    }
    if (-not $exes) { return $null }

    $compactName = Normalize-Key $cleanName
    $tokens = $cleanName.Split(' ', [StringSplitOptions]::RemoveEmptyEntries) | Where-Object { $_.Length -ge 3 } | ForEach-Object { $_.ToLowerInvariant() }

    $best = $exes | Sort-Object -Descending -Property @{
        Expression = {
            $rel = $_.FullName.Substring($dir.Length).TrimStart('\')
            $depth = ($rel -split '\\').Count - 1
            $stem = $_.BaseName.ToLowerInvariant()
            $compactStem = Normalize-Key $stem
            $score = (4 - $depth) * 40
            if ($compactName -and ($compactStem.Contains($compactName) -or $compactName.Contains($compactStem))) {
                $score += 120
            }
            foreach ($t in $tokens) {
                if ($stem.Contains($t)) { $score += 35 }
            }
            if ($stem -in @("game", "launcher", "start")) { $score += 15 }
            if ($stem.Contains("shipping")) { $score -= 10 }
            $score += [Math]::Min(30, [int]($_.Length / 1MB))
            $score
        }
    }, Length | Select-Object -First 1

    return $best
}

function Sanitize-FileName([string]$name) {
    return ($name -replace '[\\/:*?"<>|]', '').Trim()
}

$added = @()

# 1. Scan D:\Games
if (Test-Path $GamesFolder) {
    foreach ($dir in Get-ChildItem $GamesFolder -Directory) {
        if ($dir.Name.StartsWith('.') -or $dir.Name -ieq "DATA") { continue }
        if ($existingFolders.Contains($dir.Name)) { continue }

        $clean = Clean-GameName $dir.Name
        if ($existingNames.Contains((Normalize-Key $clean))) { continue }

        $exe = Find-BestGameExe $dir.FullName $clean
        if (-not $exe) { continue }
        if ($existingTargets.Contains($exe.FullName)) { continue }

        $safeName = Sanitize-FileName $clean
        $lnkPath = Join-Path $DesktopGamesDir "$safeName.lnk"
        if (-not (Test-Path $lnkPath)) {
            $sc = $shell.CreateShortcut($lnkPath)
            $sc.TargetPath = $exe.FullName
            $sc.WorkingDirectory = $exe.DirectoryName
            $sc.IconLocation = "$($exe.FullName),0"
            $sc.Save()
            $existingTargets.Add($exe.FullName) | Out-Null
            $existingNames.Add((Normalize-Key $clean)) | Out-Null
            $added += "D:\Games: $safeName -> $($exe.Name)"
        }
    }
}

# 2. Scan Steam installed games
$steamReg = Get-ItemProperty "HKCU:\Software\Valve\Steam"
if ($steamReg.SteamPath -and (Test-Path $steamReg.SteamPath)) {
    $steamRoot = $steamReg.SteamPath -replace '/', '\'
    $libFolders = New-Object System.Collections.Generic.List[string]
    $libFolders.Add($steamRoot)
    $vdf = Join-Path $steamRoot "steamapps\libraryfolders.vdf"
    if (Test-Path $vdf) {
        foreach ($line in Get-Content $vdf) {
            if ($line -match '"path"\s+"([^"]+)"') {
                $p = $matches[1] -replace '\\\\', '\'
                if ((Test-Path $p) -and -not $libFolders.Contains($p)) { $libFolders.Add($p) }
            }
        }
    }

    foreach ($lf in $libFolders) {
        $sa = Join-Path $lf "steamapps"
        foreach ($acf in Get-ChildItem $sa -Filter "appmanifest_*.acf") {
            $content = Get-Content $acf.FullName -Raw
            $appid = if ($content -match '"appid"\s+"(\d+)"') { $matches[1] } else { $null }
            $name = if ($content -match '"name"\s+"([^"]+)"') { $matches[1] } else { $null }
            if (-not $appid -or -not $name -or $appid -eq "228980") { continue }
            $url = "steam://rungameid/$appid"
            if ($existingTargets.Contains($url) -or $existingNames.Contains((Normalize-Key $name))) { continue }

            $safeName = Sanitize-FileName $name
            $urlPath = Join-Path $DesktopGamesDir "$safeName.url"
            if (-not (Test-Path $urlPath)) {
                $urlContent = "[InternetShortcut]`r`nURL=$url`r`n"
                [System.IO.File]::WriteAllText($urlPath, $urlContent)
                $existingTargets.Add($url) | Out-Null
                $existingNames.Add((Normalize-Key $name)) | Out-Null
                $added += "Steam: $safeName ($appid)"
            }
        }
    }
}

# 3. Scan Epic installed games
$epicDir = Join-Path $env:ProgramData "Epic\EpicGamesLauncher\Data\Manifests"
if (Test-Path $epicDir) {
    foreach ($itemFile in Get-ChildItem $epicDir -Filter "*.item") {
        $j = Get-Content $itemFile.FullName -Raw | ConvertFrom-Json
        if ($j.bIsIncompleteInstall -eq $true) { continue }
        if ($j.AppCategories -and -not ($j.AppCategories -contains "games")) { continue }
        if (-not $j.DisplayName -or -not $j.AppName -or -not $j.CatalogNamespace -or -not $j.CatalogItemId) { continue }

        $url = "com.epicgames.launcher://apps/$($j.CatalogNamespace)%3A$($j.CatalogItemId)%3A$($j.AppName)?action=launch&silent=true"
        if ($existingTargets.Contains($url) -or $existingNames.Contains((Normalize-Key $j.DisplayName))) { continue }

        $safeName = Sanitize-FileName $j.DisplayName
        $urlPath = Join-Path $DesktopGamesDir "$safeName.url"
        if (-not (Test-Path $urlPath)) {
            $urlContent = "[InternetShortcut]`r`nURL=$url`r`n"
            [System.IO.File]::WriteAllText($urlPath, $urlContent)
            $existingTargets.Add($url) | Out-Null
            $existingNames.Add((Normalize-Key $j.DisplayName)) | Out-Null
            $added += "Epic: $safeName"
        }
    }
}

if ($added.Count -eq 0) {
    Write-Output "NO_MISSING_GAMES (todos los juegos detectados ya estaban en $DesktopGamesDir)"
} else {
    Write-Output "ADDED ($($added.Count)):"
    $added | ForEach-Object { Write-Output "  + $_" }
}
