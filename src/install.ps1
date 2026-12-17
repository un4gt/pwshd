$ErrorActionPreference = 'Stop'
$name = 'CODEX_POWERSHELL_PATH'
$shim = $env:PWSHD_SHIM
$backup = 'Software\pwshd\Codex'
$root = [Microsoft.Win32.Registry]::CurrentUser
$userEnv = $root.OpenSubKey('Environment', $true)
$old = $userEnv.GetValue($name, $null, 'DoNotExpandEnvironmentNames')
$key = $root.OpenSubKey($backup, $true)

if ($env:PWSHD_ACTION -eq 'install') {
    if ($key) {
        if ($key.GetValue('Shim') -ne $shim -or $old -ne $shim) {
            throw '已有安装记录或用户配置已更改，请先检查原安装。'
        }
    } else {
        $key = $root.CreateSubKey($backup)
        if ($null -ne $old) {
            $key.SetValue('Original', $old)
            $key.SetValue('Kind', [string]$userEnv.GetValueKind($name))
        }
        $key.SetValue('Shim', $shim)
        try {
            [Environment]::SetEnvironmentVariable($name, $shim, 'User')
        } catch {
            $key.Dispose()
            $root.DeleteSubKey($backup)
            throw
        }
    }
    $key.SetValue('PowerShell', $env:PWSHD_REAL_PWSH)
    "已设置用户级 $name = $shim"
} else {
    if (!$key) {
        '未找到 pwshd 的 Codex 安装记录。'
        exit 0
    }
    if ($old -ne $key.GetValue('Shim')) {
        throw '用户配置已更改，保留现有值和备份。'
    }
    $original = $key.GetValue('Original')
    if ($null -eq $original) {
        [Environment]::SetEnvironmentVariable($name, [NullString]::Value, 'User')
        # Some PowerShell/.NET combinations bind null to the empty string.
        $userEnv.DeleteValue($name, $false)
    } else {
        [Environment]::SetEnvironmentVariable($name, $original, 'User')
        $userEnv.SetValue($name, $original, $key.GetValue('Kind'))
    }
    $key.Dispose()
    $root.DeleteSubKey($backup)
    "已恢复用户级 $name"
}
'请重新打开终端以使用新配置。'
