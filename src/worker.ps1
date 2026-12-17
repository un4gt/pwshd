$ErrorActionPreference = 'Stop'
$inputPipe = [IO.Pipes.AnonymousPipeClientStream]::new('In', [Console]::ReadLine())
$completion = [IO.Pipes.AnonymousPipeClientStream]::new('Out', [Console]::ReadLine())
$reader = [IO.StreamReader]::new($inputPipe, [Text.Encoding]::UTF8)
$originalOut = [Console]::Out
$originalError = [Console]::Error
$modulePath = $env:PSModulePath
$runspace = $null
$initialize = @'
Set-Location -LiteralPath $pwshdLocation -ErrorAction Stop
if ($pwshdProfile) {
    $PROFILE = $pwshdProfile[0].PSObject.Copy()
    $pwshdProfile = $null
}
if ($pwshdLoadProfile) {
    foreach ($profilePath in @($PROFILE.AllUsersAllHosts, $PROFILE.AllUsersCurrentHost,
                              $PROFILE.CurrentUserAllHosts, $PROFILE.CurrentUserCurrentHost)) {
        if ($profilePath -and [IO.File]::Exists($profilePath)) {
            . $profilePath
        }
    }
}
'@

while ($null -ne ($line = $reader.ReadLine())) {
    $document = [Text.Json.JsonDocument]::Parse($line)
    $request = $document.RootElement
    $cwd = $request.GetProperty('cwd').GetString()
    $command = $request.GetProperty('command').GetString()
    $persistent = $null -ne $request.GetProperty('session').GetString()
    $profileEnabled = $request.GetProperty('profile').GetBoolean()

    # The .NET environment and current directory are process-wide, even across runspaces.
    $previous = [Environment]::GetEnvironmentVariables()
    foreach ($entry in $request.GetProperty('environment').EnumerateArray()) {
        $key = $entry[0].GetString()
        $value = $entry[1].GetString()
        if ($previous[$key] -cne $value) {
            [Environment]::SetEnvironmentVariable($key, $value)
        }
        $previous.Remove($key)
    }
    foreach ($key in $previous.Keys) {
        [Environment]::SetEnvironmentVariable($key, $null)
    }
    if (!$env:PSModulePath) { $env:PSModulePath = $modulePath }
    $document.Dispose()
    [Environment]::CurrentDirectory = $cwd

    $newRunspace = $null -eq $runspace
    if ($newRunspace) {
        $runspace = [RunspaceFactory]::CreateRunspace($Host)
        $runspace.Open()
        # SetVariable unwraps a PSObject passed directly, losing the four
        # profile paths attached to the string by PowerShell's console host.
        $runspace.SessionStateProxy.SetVariable('pwshdProfile', @($PROFILE))
    }
    $runspace.SessionStateProxy.SetVariable('pwshdLocation', $cwd)
    $runspace.SessionStateProxy.SetVariable('pwshdLoadProfile', ($newRunspace -and $profileEnabled))
    $runspace.SessionStateProxy.SetVariable('pwshdSuccess', $null)
    $ps = [PowerShell]::Create()
    $ps.Runspace = $runspace
    $code = 1
    try {
        # Reject an incomplete script before appending the status assignment.
        # Otherwise a trailing '=' could consume that assignment as its value.
        $null = [ScriptBlock]::Create($command)
        $null = $ps.AddScript($initialize).AddCommand('Out-Default').AddStatement()
        # Capture $? inside the script, before Out-Default changes it. A top-level
        # exit skips this line, leaving the exit code with the original PSHost.
        $null = $ps.AddScript($command + [Environment]::NewLine + '$global:pwshdSuccess = $?').AddCommand('Out-Default')
        foreach ($step in $ps.Commands.Commands) {
            if ($step.IsScript) {
                $step.MergeMyResults([Management.Automation.Runspaces.PipelineResultTypes]::Error,
                                     [Management.Automation.Runspaces.PipelineResultTypes]::Output)
            }
        }
        $null = $ps.Invoke()
        if ($ps.InvocationStateInfo.State -eq 'Failed') {
            throw $ps.InvocationStateInfo.Reason
        }
        $success = $runspace.SessionStateProxy.GetVariable('pwshdSuccess')
        if ($null -eq $success) { break }
        if ($success) { $code = 0 }
    } catch {
        $originalError.WriteLine($_.Exception.GetBaseException().Message)
    } finally {
        $ps.Dispose()
        if (!$persistent) {
            $runspace.Dispose()
            $runspace = $null
        }
        [Console]::SetOut($originalOut)
        [Console]::SetError($originalError)
        [Environment]::CurrentDirectory = $PSHOME
        $originalOut.Flush()
        $originalError.Flush()
    }
    $completion.WriteByte($code)
    $completion.Flush()
}
