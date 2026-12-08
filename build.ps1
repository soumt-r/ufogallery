# Low-priority build: BelowNormal, 6 jobs. Usage: .\build.ps1 [--release] [other cargo args]
$cargoArgs = @('build', '-j', '6', '--message-format', 'short') + $args
$p = Start-Process cargo -ArgumentList $cargoArgs -NoNewWindow -PassThru -RedirectStandardError build.log
try { $p.PriorityClass = 'BelowNormal' } catch {}
$p.WaitForExit()
Get-Content build.log | Select-String -Pattern '^(src|error|warning: unused)' | Select-Object -First 80
exit $p.ExitCode
