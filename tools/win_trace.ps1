Add-Type -Path (Join-Path $PSScriptRoot "win_trace.cs"); [NvWinTrace]::Run()
