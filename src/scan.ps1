$disks = @(Get-Disk -ErrorAction SilentlyContinue | Select-Object Number,FriendlyName,Size,@{n='Style';e={$_.PartitionStyle.ToString()}},@{n='Bus';e={$_.BusType.ToString()}},@{n='Serial';e={([string]$_.SerialNumber).Trim()}},IsSystem,IsBoot,IsOffline,IsReadOnly,@{n='Health';e={[string]$_.HealthStatus}})
$parts = @(Get-Partition -ErrorAction SilentlyContinue | Select-Object DiskNumber,PartitionNumber,@{n='Letter';e={if($_.DriveLetter){[string]$_.DriveLetter}else{''}}},Size,Offset,@{n='Type';e={$_.Type.ToString()}},GptType,MbrType,IsBoot,IsSystem,IsActive,IsHidden,@{n='Paths';e={(@($_.AccessPaths) | Where-Object { $_ -like '\\?\Volume*' }) -join '|'}})
$vols = @(Get-Volume -ErrorAction SilentlyContinue | Select-Object @{n='Letter';e={if($_.DriveLetter){[string]$_.DriveLetter}else{''}}},FileSystemLabel,FileSystem,Size,SizeRemaining,Path,@{n='Health';e={[string]$_.HealthStatus}})
$used = @([IO.DriveInfo]::GetDrives() | ForEach-Object { $_.Name.Substring(0,1) })
$bl = @()
try { $sh = New-Object -ComObject Shell.Application; foreach ($v in $vols) { if ($v.Letter) { try { $st = $sh.NameSpace($v.Letter + ':\').Self.ExtendedProperty('System.Volume.BitLockerProtection'); if ($null -ne $st) { $bl += [pscustomobject]@{Letter=$v.Letter;State=[int]$st} } } catch {} } } } catch {}
$elev = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
$os = Get-CimInstance Win32_OperatingSystem -ErrorAction SilentlyContinue | Select-Object Caption,OSArchitecture
[pscustomobject]@{elevated=$elev;sysdrive=[string]$env:SystemDrive;os=$os;used=$used;disks=$disks;parts=$parts;vols=$vols;bitlocker=@($bl)} | ConvertTo-Json -Depth 4 -Compress
