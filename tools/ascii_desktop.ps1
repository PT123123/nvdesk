Add-Type -Path (Join-Path $PSScriptRoot "cardsink.cs")
[NvCardSink]::SetProcessDpiAwarenessContext(-4) | Out-Null
Add-Type -AssemblyName System.Drawing
$b = New-Object System.Drawing.Bitmap 2560, 1440
$g = [System.Drawing.Graphics]::FromImage($b); $g.CopyFromScreen(0,0,0,0,(New-Object System.Drawing.Size 2560,1440)); $g.Dispose()
$chars = ' .:-=+*#%@'
for ($i=0; $i -lt 24; $i++) {
  $row=''
  for ($j=0; $j -lt 80; $j++) {
    $c = $b.GetPixel([int]($j*32), [int]($i*60))
    $l = [int](0.299*$c.R+0.587*$c.G+0.114*$c.B)
    $row += $chars[[Math]::Min(9,[int]($l/26))]
  }
  Write-Host $row
}
