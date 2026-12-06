# Draws the Vicity app icon (a rounded tile with the VI monogram) with the
# GDI+ that ships with Windows, and writes it as PNGs and a multi-size .ico.
#
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\vicity-logo.ps1 [-Out <dir>] [-Variant sunset|night]
#
# sunset: dark monogram on a coral-to-orange tile (the launcher's logo).
# night:  coral-to-orange monogram on a near-black tile.
# The shapes are in a 1024 x 1024 box; the same geometry is in
# apps/victory/assets/vicity-logo.svg.
param(
    [string]$Out = (Join-Path $PSScriptRoot '..\apps\victory\assets'),
    [ValidateSet('sunset', 'night')][string]$Variant = 'sunset',
    [string]$Name = 'logo',
    [switch]$Large
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
$Out = [System.IO.Path]::GetFullPath($Out)
New-Item -ItemType Directory -Force $Out | Out-Null

function New-Squircle([float]$x, [float]$y, [float]$size, [float]$n) {
    # A superellipse |x|^n + |y|^n = 1: softer corners than a rounded rectangle.
    $path = New-Object System.Drawing.Drawing2D.GraphicsPath
    $pts = New-Object 'System.Collections.Generic.List[System.Drawing.PointF]'
    $r = $size / 2; $cx = $x + $r; $cy = $y + $r
    for ($i = 0; $i -lt 720; $i++) {
        $t = 2 * [Math]::PI * $i / 720
        $c = [Math]::Cos($t); $s = [Math]::Sin($t)
        $px = $cx + $r * [Math]::Sign($c) * [Math]::Pow([Math]::Abs($c), 2 / $n)
        $py = $cy + $r * [Math]::Sign($s) * [Math]::Pow([Math]::Abs($s), 2 / $n)
        $pts.Add((New-Object System.Drawing.PointF([float]$px, [float]$py)))
    }
    $path.AddPolygon($pts.ToArray())
    return $path
}

function Get-Points([float[]]$xy, [float]$scale) {
    $list = @()
    for ($i = 0; $i -lt $xy.Length; $i += 2) {
        # The monogram drawn 1.12 times its box size round the middle.
        $x = 512 + ($xy[$i] - 512) * 1.12; $y = 512 + ($xy[$i + 1] - 512) * 1.12
        $list += New-Object System.Drawing.PointF(($x * $scale), ($y * $scale))
    }
    return , $list
}

# The monogram in the 1024 box: a V split down its middle into two slanted
# blades (a stencil seam, 24 wide), and an I.
$VL = [float[]](214, 300, 348, 300, 420, 448, 420, 724)
$VR = [float[]](650, 300, 516, 300, 444, 448, 444, 724)
$I = [float[]](692, 300, 810, 300, 810, 724, 692, 724)

function Draw-Tile([int]$size) {
    $bmp = New-Object System.Drawing.Bitmap($size, $size, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $g.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
    $g.CompositingQuality = [System.Drawing.Drawing2D.CompositingQuality]::HighQuality
    $g.Clear([System.Drawing.Color]::Transparent)
    $k = $size / 1024.0
    $tile = New-Squircle 0 0 $size 5.0

    $coral = [System.Drawing.Color]::FromArgb(255, 0xFF, 0x4D, 0x7E)
    $orange = [System.Drawing.Color]::FromArgb(255, 0xFF, 0x9A, 0x3C)
    $ink = [System.Drawing.Color]::FromArgb(255, 0x14, 0x10, 0x1A)
    $night = [System.Drawing.Color]::FromArgb(255, 0x17, 0x13, 0x1F)
    $nightLow = [System.Drawing.Color]::FromArgb(255, 0x0E, 0x0B, 0x13)

    $p0 = New-Object System.Drawing.PointF(0, 0)
    $p1 = New-Object System.Drawing.PointF($size, $size)
    if ($Variant -eq 'sunset') {
        $fill = New-Object System.Drawing.Drawing2D.LinearGradientBrush($p0, $p1, $coral, $orange)
    } else {
        $fill = New-Object System.Drawing.Drawing2D.LinearGradientBrush((New-Object System.Drawing.PointF(0, 0)), (New-Object System.Drawing.PointF(0, $size)), $night, $nightLow)
    }
    $g.FillPath($fill, $tile)

    # A soft light from the top, as app icons have.
    $g.SetClip($tile)
    $shine = New-Object System.Drawing.Drawing2D.LinearGradientBrush((New-Object System.Drawing.PointF(0, 0)), (New-Object System.Drawing.PointF(0, ($size * 0.55))),
        [System.Drawing.Color]::FromArgb(($(if ($Variant -eq 'sunset') { 46 } else { 22 })), 255, 255, 255), [System.Drawing.Color]::FromArgb(0, 255, 255, 255))
    $g.FillRectangle($shine, 0, 0, $size, [int]($size * 0.55))
    $g.ResetClip()

    $glyph = New-Object System.Drawing.Drawing2D.GraphicsPath
    $glyph.AddPolygon((Get-Points $VL $k))
    $glyph.AddPolygon((Get-Points $VR $k))
    $glyph.AddPolygon((Get-Points $I $k))
    if ($Variant -eq 'sunset') {
        $brush = New-Object System.Drawing.SolidBrush($ink)
    } else {
        $brush = New-Object System.Drawing.Drawing2D.LinearGradientBrush((New-Object System.Drawing.PointF((236 * $k), (300 * $k))), (New-Object System.Drawing.PointF((866 * $k), (724 * $k))), $coral, $orange)
    }
    $g.FillPath($brush, $glyph)

    # A hairline round the tile so it holds on dark and light grounds.
    $edge = New-Object System.Drawing.Pen([System.Drawing.Color]::FromArgb(($(if ($Variant -eq 'sunset') { 40 } else { 34 })), 255, 255, 255), [float]([Math]::Max(1.0, $size / 256.0)))
    $g.DrawPath($edge, $tile)
    $g.Dispose()
    return $bmp
}

function Shrink([System.Drawing.Bitmap]$big, [int]$size) {
    $bmp = New-Object System.Drawing.Bitmap($size, $size, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
    $g.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
    $g.CompositingQuality = [System.Drawing.Drawing2D.CompositingQuality]::HighQuality
    $g.Clear([System.Drawing.Color]::Transparent)
    $g.DrawImage($big, 0, 0, $size, $size)
    $g.Dispose()
    return $bmp
}

$big = Draw-Tile 2048
$png = [System.Drawing.Imaging.ImageFormat]::Png
foreach ($s in $(if ($Large) { 1024, 256 } else { , 256 })) {
    $b = Shrink $big $s
    $file = if ($s -eq 256) { "$Name.png" } else { "$Name-$s.png" }
    $b.Save((Join-Path $Out $file), $png)
    $b.Dispose()
}

# A .ico with PNG entries (Windows Vista on reads them), for the executables later.
$sizes = 16, 20, 24, 32, 40, 48, 64, 128, 256
$blobs = @()
foreach ($s in $sizes) {
    $b = Shrink $big $s
    $ms = New-Object System.IO.MemoryStream
    $b.Save($ms, $png)
    $blobs += , $ms.ToArray()
    $b.Dispose()
}
$ico = New-Object System.IO.MemoryStream
$w = New-Object System.IO.BinaryWriter($ico)
$w.Write([UInt16]0); $w.Write([UInt16]1); $w.Write([UInt16]$sizes.Count)
$offset = 6 + 16 * $sizes.Count
for ($i = 0; $i -lt $sizes.Count; $i++) {
    $s = $sizes[$i]
    $w.Write([byte]($(if ($s -ge 256) { 0 } else { $s }))); $w.Write([byte]($(if ($s -ge 256) { 0 } else { $s })))
    $w.Write([byte]0); $w.Write([byte]0); $w.Write([UInt16]1); $w.Write([UInt16]32)
    $w.Write([UInt32]$blobs[$i].Length); $w.Write([UInt32]$offset)
    $offset += $blobs[$i].Length
}
foreach ($blob in $blobs) { $w.Write($blob) }
$w.Flush()
[System.IO.File]::WriteAllBytes((Join-Path $Out "$Name.ico"), $ico.ToArray())
$big.Dispose()
Write-Output "wrote $Name.png$(if ($Large) { ", $Name-1024.png" }), $Name.ico to $Out"
