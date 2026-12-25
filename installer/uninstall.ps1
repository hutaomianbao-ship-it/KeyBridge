# KeyBridge 卸载脚本
$ErrorActionPreference = "SilentlyContinue"

Write-Host "正在卸载 KeyBridge..." -ForegroundColor Cyan

Get-Process -Name "KeyBridge" | Stop-Process -Force
Start-Sleep -Milliseconds 400

# 移除开机自启项（注册表 + 启动文件夹快捷方式）
Remove-ItemProperty -Path "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run" -Name "KeyBridge"
Remove-Item -Path (Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\Startup\KeyBridge.lnk") -Force
# 移除已安装程序注册表项
Remove-Item -Path "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\KeyBridge" -Recurse -Force

# 移除快捷方式
Remove-Item -Path (Join-Path ([Environment]::GetFolderPath("Desktop")) "KeyBridge.lnk") -Force
Remove-Item -Path (Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\KeyBridge") -Recurse -Force

# 移除程序目录
$InstallDir = Join-Path $env:LOCALAPPDATA "KeyBridge"
if (Test-Path $InstallDir) {
    Remove-Item -Path $InstallDir -Recurse -Force
}

Write-Host "KeyBridge 已完全卸载。" -ForegroundColor Green
Start-Sleep -Seconds 2
