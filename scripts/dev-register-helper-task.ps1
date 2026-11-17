<#
.SYNOPSIS
    Dev-only: register (or unregister) drivecap's elevated snapshot-helper
    scheduled task, \Drivecap\Snapshot.

.DESCRIPTION
    Must run elevated. Registers a task that runs as SYSTEM with highest
    privileges, has no triggers (started on demand only), and whose
    security descriptor grants the owner read + execute so the unelevated
    tray app can start it without a UAC prompt (ADR-0004).

    The MSI does the same at install time; this script exists so a
    developer can point the task at a local build.

    SECURITY: the task runs its exe as SYSTEM. If the exe (or its folder)
    is writable by the user, anything running as the user can swap the exe
    and get SYSTEM. Production installs point it at Program Files (MSI,
    admin-only writable). A dev build under target\ is user-writable, so
    the script warns loudly - keep the registration short-lived and ALWAYS
    run -Unregister as soon as testing is done.

.PARAMETER Exe
    Absolute path to drivecap.exe the task should run.

.PARAMETER Arguments
    Command-line arguments for the task action. Default: helper

.PARAMETER OwnerSid
    SID granted GR GX on the task. Default: the SID of the account running
    this script (for an admin with a split token, the same SID as the
    unelevated session).

.PARAMETER Unregister
    Remove the task (and the \Drivecap folder if it is then empty).

.EXAMPLE
    .\scripts\dev-register-helper-task.ps1 -Exe C:\dev\claude\drivecap\target\debug\drivecap.exe -Arguments 'helper --proof'

.EXAMPLE
    .\scripts\dev-register-helper-task.ps1 -Unregister
#>
[CmdletBinding()]
param(
    [string]$Exe,
    [string]$Arguments = 'helper',
    [string]$OwnerSid = ([System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value),
    [switch]$Unregister
)

$ErrorActionPreference = 'Stop'

$TaskFolder = '\Drivecap'
$TaskName = 'Snapshot'

$principal = New-Object System.Security.Principal.WindowsPrincipal(
    [System.Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([System.Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'This script must run elevated (Run as administrator).'
}

$svc = New-Object -ComObject 'Schedule.Service'
$svc.Connect()

if ($Unregister) {
    try {
        $folder = $svc.GetFolder($TaskFolder)
        $folder.DeleteTask($TaskName, 0)
        Write-Host "Removed $TaskFolder\$TaskName"
        if ($folder.GetTasks(1).Count -eq 0) {
            $svc.GetFolder('\').DeleteFolder('Drivecap', 0)
            Write-Host "Removed folder $TaskFolder"
        }
    } catch {
        Write-Host "Nothing to remove: $($_.Exception.Message)"
    }
    return
}

if (-not $Exe) { throw '-Exe <path to drivecap.exe> is required.' }
$Exe = (Resolve-Path -LiteralPath $Exe).Path

# Identities allowed to write the exe without that being an escalation path.
$trustedSids = @(
    'S-1-5-18',                                                        # SYSTEM
    'S-1-5-32-544',                                                    # Administrators
    'S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464', # TrustedInstaller
    'S-1-3-0'                                                          # CREATOR OWNER (inherit-only)
)
$writeRights = [System.Security.AccessControl.FileSystemRights]'WriteData, AppendData, Delete, ChangePermissions, TakeOwnership'
function Get-UntrustedWriters([string]$path) {
    (Get-Acl -LiteralPath $path).Access | Where-Object {
        $_.AccessControlType -eq 'Allow' -and
        ($_.FileSystemRights -band $writeRights) -and
        ($trustedSids -notcontains $_.IdentityReference.Translate([System.Security.Principal.SecurityIdentifier]).Value)
    } | ForEach-Object { "$($_.IdentityReference) on $path" }
}
$writers = @(Get-UntrustedWriters $Exe) + @(Get-UntrustedWriters (Split-Path -Parent $Exe))
if ($writers.Count -gt 0 -or -not $Exe.StartsWith($env:ProgramFiles + '\', 'OrdinalIgnoreCase')) {
    Write-Host ''
    Write-Host '!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!' -ForegroundColor Red
    Write-Host "WARNING: $Exe is not in an admin-only-writable location." -ForegroundColor Red
    $writers | ForEach-Object { Write-Host "  writable by: $_" -ForegroundColor Red }
    Write-Host 'Anything running as those accounts can replace the exe and run code as' -ForegroundColor Red
    Write-Host 'SYSTEM. Dev testing only - run this script with -Unregister when done.' -ForegroundColor Red
    Write-Host '!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!' -ForegroundColor Red
    Write-Host ''
}

function Escape-Xml([string]$s) { [System.Security.SecurityElement]::Escape($s) }

$xml = @"
<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.4" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Author>Drivecap</Author>
    <Description>Drivecap snapshot helper: reads volume metadata to explain disk usage. Started on demand by the Drivecap tray app.</Description>
  </RegistrationInfo>
  <Triggers />
  <Principals>
    <Principal id="Author">
      <UserId>S-1-5-18</UserId>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT5M</ExecutionTimeLimit>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>"$(Escape-Xml $Exe)"</Command>
      <Arguments>$(Escape-Xml $Arguments)</Arguments>
    </Exec>
  </Actions>
</Task>
"@

Register-ScheduledTask -TaskName $TaskName -TaskPath "$TaskFolder\" -Xml $xml -Force | Out-Null
Write-Host "Registered $TaskFolder\$TaskName -> `"$Exe`" $Arguments"

# The owner must be able to open the folder to reach the task. Set before
# the task's own descriptor so nothing inherited overwrites it.
$folderSddl = "D:(A;;FA;;;SY)(A;;FA;;;BA)(A;;GR;;;$OwnerSid)"
$svc.GetFolder($TaskFolder).SetSecurityDescriptor($folderSddl, 0)
Write-Host "Folder security descriptor: $folderSddl"

# SYSTEM and Administrators: full access. Owner: read + execute (enough to
# start the task on demand, not to change what it runs).
$sddl = "D:(A;;FA;;;SY)(A;;FA;;;BA)(A;;GRGX;;;$OwnerSid)"
$task = $svc.GetFolder($TaskFolder).GetTask($TaskName)
$task.SetSecurityDescriptor($sddl, 0)
Write-Host "Security descriptor: $sddl"
