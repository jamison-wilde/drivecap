<#
.SYNOPSIS
    Dev-only: register, verify or unregister drivecap's elevated
    snapshot-helper scheduled task, \Drivecap\Snapshot (ADR-0004).

.DESCRIPTION
    Registering needs an elevated shell. It creates a task that runs as
    SYSTEM with highest privileges and no triggers (started on demand only).
    Its protected security descriptor gives the owner read + execute only,
    so the unelevated tray app can start the task without a UAC prompt but
    cannot change it. The script then reads back the effective descriptors
    and fails if they differ from that.

    The MSI does the same at install time (Task 11). This script lets a
    developer point the task at a local build.

    SECURITY: the task runs its exe as SYSTEM. If the user can write the
    exe, its folder (DLL planting), or replace any ancestor folder,
    anything running as the user can swap the code and get SYSTEM. The
    script walks the exe, its folder and every ancestor, and refuses a
    user-writable location unless -AllowUserWritable is given. Such a
    registration is a live user-to-SYSTEM hole: ALWAYS run -Unregister
    (elevated) as soon as testing is done.

.PARAMETER Exe
    Absolute path to the drivecap.exe the task should run.

.PARAMETER Arguments
    Arguments for the task action. Default: helper. Never pass $(Arg0)-style
    placeholders: they let any caller of Run inject arguments into a SYSTEM
    process. The script refuses them.

.PARAMETER OwnerSid
    SID granted GR GX on the task. Default: the SID of the account running
    this script. For an admin with a split token this is the same SID as the
    unelevated session.

.PARAMETER AllowUserWritable
    Register even though the exe location is user-writable (dev only).

.PARAMETER VerifyOnly
    Elevation not needed; changes nothing. Checks:
    - the registered task's effective security descriptors
    - that it has exactly one Exec action
    - that Command, Arguments and WorkingDirectory contain no $(ArgN)
      placeholder
    - that Arguments is exactly -Arguments (default: helper)
    - the exe location
    Exits 1 on any problem, 2 when no task is registered.

.PARAMETER Unregister
    Remove the task, the \Drivecap folder if it is then empty, and the
    proof file %ProgramData%\Drivecap\proof.txt. Exits 1 on any failure
    other than "already absent".

.EXAMPLE
    .\scripts\dev-register-helper-task.ps1 -Exe 'C:\Program Files\Drivecap-dev\drivecap.exe' -Arguments 'helper --proof'

.EXAMPLE
    .\scripts\dev-register-helper-task.ps1 -VerifyOnly

.EXAMPLE
    .\scripts\dev-register-helper-task.ps1 -Unregister
#>
[CmdletBinding()]
param(
    [string]$Exe,
    [string]$Arguments = 'helper',
    [string]$OwnerSid = ([System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value),
    [switch]$AllowUserWritable,
    [switch]$VerifyOnly,
    [switch]$Unregister
)

$ErrorActionPreference = 'Stop'

$TaskFolder = '\Drivecap'
$TaskName = 'Snapshot'
$SidSystem = 'S-1-5-18'
$SidAdmins = 'S-1-5-32-544'
$SidTrustedInstaller = 'S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464'

# Owner BA, not SY: an elevated admin may stamp BA (a group it holds with
# SE_GROUP_OWNER) without SeRestorePrivilege, and in an admin's UNELEVATED
# split token BA is deny-only. So no unelevated token gets the owner's
# implicit READ_CONTROL + WRITE_DAC. Never the user: an owner can rewrite
# the DACL, grant itself write, and change the action.
# P = protected: nothing is inherited from the root task folder, whose
# inheritable ACEs grant Authenticated Users FW.
function Get-FolderSddl([string]$owner) { "O:BAG:SYD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;GR;;;$owner)" }
function Get-TaskSddl([string]$owner) { "O:BAG:SYD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;GRGX;;;$owner)" }

# Rights a non-admin SID may hold. Task Scheduler stores generic rights
# mapped to file-style rights, so accept both spellings.
$FolderAllowedMask = [Convert]::ToInt64('80120089', 16)   # GR | FILE_GENERIC_READ
$TaskAllowedMask = [Convert]::ToInt64('A01200A9', 16)     # GR | GX | FILE_GENERIC_READ | FILE_GENERIC_EXECUTE
$TASK_DONT_ADD_PRINCIPAL_ACE = 0x10
$OWNER_AND_DACL = 0x5                                      # OWNER_ | DACL_SECURITY_INFORMATION

function Test-NotFound($err) {
    $codes = @(-2147024894, -2147024893)   # 0x80070002, 0x80070003
    $e = $err.Exception
    while ($e) {
        if ($codes -contains $e.HResult) { return $true }
        $e = $e.InnerException
    }
    return $false
}

# Throws unless $sddl has owner SY/BA, a protected DACL, and grants every
# other SID no right outside $allowedMask.
function Assert-Sd([string]$what, [string]$sddl, [int64]$allowedMask) {
    $sd = New-Object System.Security.AccessControl.RawSecurityDescriptor($sddl)
    $problems = @()
    if (@($SidSystem, $SidAdmins) -notcontains $sd.Owner.Value) {
        $problems += "owner is $($sd.Owner.Value) (must be SY or BA)"
    }
    if (-not ($sd.ControlFlags -band [System.Security.AccessControl.ControlFlags]::DiscretionaryAclProtected)) {
        $problems += 'DACL is not protected (inherits ACEs)'
    }
    foreach ($ace in $sd.DiscretionaryAcl) {
        if ($ace.AceQualifier -ne [System.Security.AccessControl.AceQualifier]::AccessAllowed) { continue }
        if (@($SidSystem, $SidAdmins) -contains $ace.SecurityIdentifier.Value) { continue }
        $mask = [int64]$ace.AccessMask -band [Convert]::ToInt64('FFFFFFFF', 16)
        if (($mask -band (-bnot $allowedMask)) -ne 0) {
            $problems += ('grants {0} 0x{1:x8}' -f $ace.SecurityIdentifier.Value, $mask)
        }
    }
    if ($problems.Count -gt 0) {
        throw "$what security descriptor rejected: $($problems -join '; ')`n  effective: $sddl"
    }
    Write-Host "$what security descriptor OK: $sddl"
}

# File-system rights that let a non-admin replace what SYSTEM will run.
$R = [System.Security.AccessControl.FileSystemRights]
$GenericWriteBits = [Convert]::ToInt64('50000000', 16)    # GENERIC_ALL | GENERIC_WRITE
$ExeFileRights = [int64]($R::WriteData -bor $R::AppendData -bor $R::Delete -bor $R::ChangePermissions -bor $R::TakeOwnership)
$ExeDirRights = [int64]($R::CreateFiles -bor $R::DeleteSubdirectoriesAndFiles -bor $R::Delete -bor $R::ChangePermissions -bor $R::TakeOwnership)
$AncestorRights = [int64]($R::DeleteSubdirectoriesAndFiles -bor $R::Delete -bor $R::ChangePermissions -bor $R::TakeOwnership)
$TrustedFsSids = @($SidSystem, $SidAdmins, $SidTrustedInstaller)

function Get-UntrustedWriters([string]$path, [int64]$rights) {
    $acl = Get-Acl -LiteralPath $path
    # Read SIDs directly: some names (ALL APPLICATION PACKAGES) do not
    # translate back.
    $sidType = [System.Security.Principal.SecurityIdentifier]
    $owner = $acl.GetOwner($sidType).Value
    if ($TrustedFsSids -notcontains $owner) { "owner $($acl.Owner) of $path" }
    foreach ($a in $acl.GetAccessRules($true, $true, $sidType)) {
        if ($a.AccessControlType -ne 'Allow') { continue }
        if ($a.PropagationFlags -band [System.Security.AccessControl.PropagationFlags]::InheritOnly) { continue }
        $sid = $a.IdentityReference.Value
        if ($TrustedFsSids -contains $sid) { continue }
        $mask = [int64]$a.FileSystemRights -band [Convert]::ToInt64('FFFFFFFF', 16)
        if ($mask -band ($rights -bor $GenericWriteBits)) { "$($a.IdentityReference) on $path ($($a.FileSystemRights))" }
    }
}

# The exe, its folder (DLL planting) and every ancestor (rename-away).
function Get-ExeLocationWriters([string]$exePath) {
    $found = @(Get-UntrustedWriters $exePath $ExeFileRights)
    $dir = Split-Path -Parent $exePath
    $found += @(Get-UntrustedWriters $dir $ExeDirRights)
    $p = Split-Path -Parent $dir
    while ($p) {
        $found += @(Get-UntrustedWriters $p $AncestorRights)
        $p = Split-Path -Parent $p
    }
    $found
}

function Show-Writers([string]$exePath, $writers) {
    Write-Host ''
    Write-Host ('!' * 72) -ForegroundColor Red
    Write-Host "WARNING: $exePath is NOT in an admin-only-writable location." -ForegroundColor Red
    $writers | ForEach-Object { Write-Host "  $_" -ForegroundColor Red }
    Write-Host 'Anything running as those accounts can replace the exe (or plant a DLL' -ForegroundColor Red
    Write-Host 'next to it) and run code as SYSTEM. Run -Unregister when done.' -ForegroundColor Red
    Write-Host ('!' * 72) -ForegroundColor Red
    Write-Host ''
}

function Assert-NoArgPlaceholders([string]$value, [string]$field = 'Arguments') {
    if ($value -match '\$\(\s*Arg\d+\s*\)') {
        throw "$field '$value' contains a `$(ArgN) placeholder; callers of Run could inject arguments into SYSTEM."
    }
}

# Exactly one Exec action, no placeholders anywhere in it, and Arguments
# exactly as expected. Returns the Exec node.
function Assert-Action([string]$taskXml, [string]$expectedArgs) {
    $actions = @(([xml]$taskXml).Task.Actions.ChildNodes | Where-Object { $_.NodeType -eq 'Element' })
    if ($actions.Count -ne 1 -or $actions[0].LocalName -ne 'Exec') {
        throw "expected exactly one Exec action, found: $(($actions | ForEach-Object LocalName) -join ', ')"
    }
    $exec = $actions[0]
    foreach ($field in 'Command', 'Arguments', 'WorkingDirectory') {
        Assert-NoArgPlaceholders ([string]$exec.$field) $field
    }
    if ([string]$exec.Arguments -cne $expectedArgs) {
        throw "Arguments are '$($exec.Arguments)'; expected exactly '$expectedArgs'"
    }
    $exec
}

try {
    $svc = New-Object -ComObject 'Schedule.Service'
    $svc.Connect()

    if ($VerifyOnly) {
        try { $folder = $svc.GetFolder($TaskFolder); $task = $folder.GetTask($TaskName) }
        catch { if (Test-NotFound $_) { Write-Host "$TaskFolder\$TaskName is not registered"; exit 2 } else { throw } }
        Assert-Sd 'Folder' $folder.GetSecurityDescriptor($OWNER_AND_DACL) $FolderAllowedMask
        Assert-Sd 'Task' $task.GetSecurityDescriptor($OWNER_AND_DACL) $TaskAllowedMask
        $exec = Assert-Action $task.Xml $Arguments
        $cmd = ([string]$exec.Command).Trim('"')
        $writers = @(Get-ExeLocationWriters $cmd)
        if ($writers.Count -gt 0) { Show-Writers $cmd $writers; throw 'exe location is user-writable' }
        Write-Host "Action OK: `"$cmd`" $($exec.Arguments)"
        exit 0
    }

    $principal = New-Object System.Security.Principal.WindowsPrincipal(
        [System.Security.Principal.WindowsIdentity]::GetCurrent())
    if (-not $principal.IsInRole([System.Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'This script must run elevated (Run as administrator).'
    }

    if ($Unregister) {
        $folder = $null
        try { $folder = $svc.GetFolder($TaskFolder) }
        catch { if (Test-NotFound $_) { Write-Host "No $TaskFolder folder" } else { throw } }
        if ($folder) {
            try { $folder.DeleteTask($TaskName, 0); Write-Host "Removed $TaskFolder\$TaskName" }
            catch { if (Test-NotFound $_) { Write-Host "No $TaskFolder\$TaskName task" } else { throw } }
            if ($folder.GetTasks(1).Count -eq 0) {
                $svc.GetFolder('\').DeleteFolder('Drivecap', 0)
                Write-Host "Removed folder $TaskFolder"
            } else {
                Write-Host "Kept $TaskFolder (other tasks remain)"
            }
        }
        # Confirm it is gone rather than trusting the calls above.
        $stillThere = $true
        try { $null = $svc.GetFolder($TaskFolder).GetTask($TaskName) }
        catch { if (Test-NotFound $_) { $stillThere = $false } else { throw } }
        if ($stillThere) { throw "$TaskFolder\$TaskName still exists after delete" }

        $store = Join-Path $env:ProgramData 'Drivecap'
        $proof = Join-Path $store 'proof.txt'
        if (Test-Path -LiteralPath $proof) {
            $item = Get-Item -LiteralPath $proof -Force
            if ($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint) {
                throw "$proof is a reparse point; not touching it"
            }
            Remove-Item -LiteralPath $proof -Force
            Write-Host "Removed $proof"
        }
        if ((Test-Path -LiteralPath $store) -and -not (Get-ChildItem -LiteralPath $store -Force)) {
            $dirItem = Get-Item -LiteralPath $store -Force
            if (-not ($dirItem.Attributes -band [System.IO.FileAttributes]::ReparsePoint)) {
                Remove-Item -LiteralPath $store -Force
                Write-Host "Removed empty $store"
            }
        }
        Write-Host 'Unregister complete.'
        exit 0
    }

    if (-not $Exe) { throw '-Exe <path to drivecap.exe> is required.' }
    $Exe = (Resolve-Path -LiteralPath $Exe).Path
    Assert-NoArgPlaceholders $Arguments

    $writers = @(Get-ExeLocationWriters $Exe)
    if ($writers.Count -gt 0) {
        Show-Writers $Exe $writers
        if (-not $AllowUserWritable) {
            throw 'Refusing to register: pass -AllowUserWritable to accept this for a short dev test.'
        }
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

    # Folder first, so the owner can open it to reach the task.
    $folder = $svc.GetFolder($TaskFolder)
    $folder.SetSecurityDescriptor((Get-FolderSddl $OwnerSid), 0)
    # TASK_DONT_ADD_PRINCIPAL_ACE: keep the stored DACL exactly as written.
    $task = $folder.GetTask($TaskName)
    $task.SetSecurityDescriptor((Get-TaskSddl $OwnerSid), $TASK_DONT_ADD_PRINCIPAL_ACE)

    # Verify what Task Scheduler actually stored.
    Assert-Sd 'Folder' $svc.GetFolder($TaskFolder).GetSecurityDescriptor($OWNER_AND_DACL) $FolderAllowedMask
    Assert-Sd 'Task' $svc.GetFolder($TaskFolder).GetTask($TaskName).GetSecurityDescriptor($OWNER_AND_DACL) $TaskAllowedMask
    if ($writers.Count -gt 0) {
        Write-Host 'Registered against a USER-WRITABLE exe: run -Unregister as soon as testing ends.' -ForegroundColor Red
    }
    exit 0
} catch {
    Write-Host "FAILED: $($_.Exception.Message)" -ForegroundColor Red
    exit 1
}
