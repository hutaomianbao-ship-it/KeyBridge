# KeyBridge 一键安装脚本（纯 64 位 Windows）
param(
    [switch]$Silent
)

$ErrorActionPreference = "Stop"

# 校验 64 位系统
if (-not [Environment]::Is64BitOperatingSystem) {
    Write-Host "错误：KeyBridge 仅支持 64 位 Windows 系统。" -ForegroundColor Red
    if (-not $Silent) { Read-Host "按回车键退出" }
    exit 1
}

$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$SourceExe = Join-Path $ScriptDir "KeyBridge.exe"
if (-not (Test-Path $SourceExe)) {
    $SourceExe = Join-Path (Split-Path -Parent $ScriptDir) "dist\KeyBridge.exe"
}
if (-not (Test-Path $SourceExe)) {
    Write-Host "错误：未找到 KeyBridge.exe，请确保安装脚本与 KeyBridge.exe 位于同一目录。" -ForegroundColor Red
    if (-not $Silent) { Read-Host "按回车键退出" }
    exit 1
}

$InstallDir = Join-Path $env:LOCALAPPDATA "KeyBridge"
$TargetExe = Join-Path $InstallDir "KeyBridge.exe"
$UninstallScript = Join-Path $InstallDir "uninstall.ps1"

Write-Host "========================================" -ForegroundColor Cyan
Write-Host "   KeyBridge v1.0.1 (64-bit) 安装向导" -ForegroundColor Cyan
Write-Host "========================================" -ForegroundColor Cyan

# 若正在运行则先关闭旧进程
Get-Process -Name "KeyBridge" -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 400

New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
Copy-Item -Path $SourceExe -Destination $TargetExe -Force

$SrcUninstall = Join-Path $ScriptDir "uninstall.ps1"
if (Test-Path $SrcUninstall) {
    Copy-Item -Path $SrcUninstall -Destination $UninstallScript -Force
}

# 创建桌面与开始菜单快捷方式
$WshShell = New-Object -ComObject WScript.Shell

$DesktopShortcutPath = Join-Path ([Environment]::GetFolderPath("Desktop")) "KeyBridge.lnk"
$Shortcut = $WshShell.CreateShortcut($DesktopShortcutPath)
$Shortcut.TargetPath = $TargetExe
$Shortcut.WorkingDirectory = $InstallDir
$Shortcut.IconLocation = "$TargetExe,0"
$Shortcut.Description = "KeyBridge - 局域网键鼠共享工具 (纯64位)"
$Shortcut.Save()

$StartMenuDir = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\KeyBridge"
New-Item -ItemType Directory -Force -Path $StartMenuDir | Out-Null
$StartShortcutPath = Join-Path $StartMenuDir "KeyBridge.lnk"
$Shortcut2 = $WshShell.CreateShortcut($StartShortcutPath)
$Shortcut2.TargetPath = $TargetExe
$Shortcut2.WorkingDirectory = $InstallDir
$Shortcut2.IconLocation = "$TargetExe,0"
$Shortcut2.Description = "KeyBridge - 局域网键鼠共享工具 (纯64位)"
$Shortcut2.Save()

# 注册到 Windows“应用和功能”列表，支持在系统设置中一键卸载
$RegPath = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\KeyBridge"
New-Item -Path $RegPath -Force | Out-Null
Set-ItemProperty -Path $RegPath -Name "DisplayName" -Value "KeyBridge (64-bit)"
Set-ItemProperty -Path $RegPath -Name "DisplayVersion" -Value "1.0.1"
Set-ItemProperty -Path $RegPath -Name "Publisher" -Value "KeyBridge"
Set-ItemProperty -Path $RegPath -Name "DisplayIcon" -Value $TargetExe
Set-ItemProperty -Path $RegPath -Name "InstallLocation" -Value $InstallDir
Set-ItemProperty -Path $RegPath -Name "UninstallString" -Value "powershell.exe -ExecutionPolicy Bypass -File `"$UninstallScript`""
Set-ItemProperty -Path $RegPath -Name "NoModify" -Value 1 -Type DWord
Set-ItemProperty -Path $RegPath -Name "NoRepair" -Value 1 -Type DWord

# 若具有管理员权限，自动添加局域网防火墙放行规则（TCP 27840 + UDP 27841）
$IsAdmin = ([Security.Principal.WindowsPrincipal] [Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if ($IsAdmin) {
    try {
        Remove-NetFirewallRule -DisplayName "KeyBridge LAN TCP" -ErrorAction SilentlyContinue
        Remove-NetFirewallRule -DisplayName "KeyBridge LAN UDP Discovery" -ErrorAction SilentlyContinue
        New-NetFirewallRule -DisplayName "KeyBridge LAN TCP" -Direction Inbound -Protocol TCP -LocalPort 27840 -Action Allow -Profile Private,Domain | Out-Null
        New-NetFirewallRule -DisplayName "KeyBridge LAN UDP Discovery" -Direction Inbound -Protocol UDP -LocalPort 27841 -Action Allow -Profile Private,Domain | Out-Null
        Write-Host "[完成] 已自动配置 Windows 局域网防火墙放行规则 (TCP 27840 / UDP 27841)" -ForegroundColor Green
    } catch {
        Write-Host "[提示] 防火墙规则配置跳过：首次运行时请在系统弹窗点击“允许访问”" -ForegroundColor Yellow
    }
} else {
    Write-Host "[提示] 首次在副电脑启动时，如弹出 Windows 防火墙提示，请勾选“专用网络”并点击“允许访问”。" -ForegroundColor Yellow
}

Write-Host ""
Write-Host "[安装成功] 安装路径：$InstallDir" -ForegroundColor Green
Write-Host "已创建桌面快捷方式与开始菜单入口。" -ForegroundColor Green

if (-not $Silent) {
    Start-Process -FilePath $TargetExe
    Write-Host "已自动启动 KeyBridge。" -ForegroundColor Cyan
    Start-Sleep -Seconds 2
}
