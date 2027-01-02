#requires -Version 5.1
# Run from any directory. Both WinUI programs use the same resource dictionary.
$ErrorActionPreference = 'Stop'
$launcher = Split-Path -Parent $PSScriptRoot
$resw = [xml](Get-Content -Raw -Encoding UTF8 -LiteralPath (Join-Path $launcher 'Strings/zh-Hans/Resources.resw'))
$arity = [System.Collections.Generic.Dictionary[string,int]]::new([StringComparer]::Ordinal)
$used = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
foreach ($entry in $resw.SelectNodes('/root/data')) {
    $key = $entry.GetAttribute('name')
    $text = $entry.SelectSingleNode('value').InnerText
    if (!$key -or $arity.ContainsKey($key)) { throw "Missing or duplicate resource name '$key'" }
    if ([string]::IsNullOrWhiteSpace($text) -or $text -match '[\u00B7\u3000\u300C\u300D]| {2,}') {
        throw "Empty or forbidden resource text in $key"
    }
    # Ui.cpp supports single-digit, zero-based positional parameters.
    $slots = [regex]::Matches($text, '\{[0-9]\}')
    if (($text -replace '\{[0-9]\}', '') -match '[{}]') { throw "Malformed placeholder in $key" }
    $count = @($slots | ForEach-Object { $_.Value } | Sort-Object -Unique).Count
    for ($i = 0; $i -lt $count; ++$i) {
        if (!$text.Contains("{$i}")) { throw "Missing placeholder {$i} in $key" }
    }
    $arity.Add($key, $count)
}

function Assert-ResourceReference([string]$Key, [int]$Count = 0) {
    if (!$arity.ContainsKey($Key)) { throw "Missing resource $Key" }
    if ($arity[$Key] -ne $Count) { throw "$Key expects $($arity[$Key]) arguments, received $Count" }
    [void]$used.Add($Key)
}

$properties = @{
    TextBlock='Text'; Run='Text'; InfoBar='Message'; TextBox='Header'; NumberBox='Header'; ComboBox='Header'
    NavigationViewItem='Content'; Button='Content'; CheckBox='Content'; ComboBoxItem='Content'
    RadioButtons='Header'; RadioButton='Content'; MenuFlyoutItem='Text'
    BitmapIcon='[using:Microsoft.UI.Xaml.Automation]AutomationProperties.Name'
}
$visible = 'Text|Content|Message|Header|Title|PlaceholderText|ToolTip|AutomationProperties\.Name|HelpText|Label|(?:Primary|Secondary|Close)ButtonText|KeyboardAcceleratorTextOverride'
foreach ($file in Get-ChildItem -LiteralPath $launcher -Filter '*.xaml') {
    $xml = [xml](Get-Content -Raw -Encoding UTF8 -LiteralPath $file.FullName)
    foreach ($node in $xml.SelectNodes('//*')) {
        $uid = $node.GetAttribute('Uid', 'http://schemas.microsoft.com/winfx/2006/xaml')
        if ($uid) {
            $property = $properties[$node.LocalName]
            if (!$property) { throw "Unmapped x:Uid type $($node.LocalName)" }
            Assert-ResourceReference "$uid.$property"
        }
        foreach ($attr in $node.Attributes) {
            if ($attr.LocalName -match "^(?:$visible)$" -and $attr.Value -match '^\s*[^{\s]') {
                throw "Literal XAML text in $($node.Name).$($attr.Name)"
            }
        }
    }
    if ($xml.SelectSingleNode('//text()[normalize-space()]')) { throw "Literal text in $file" }
}

$cpp = (Get-ChildItem -LiteralPath $launcher -File | Where-Object Extension -in '.cpp','.h' |
    ForEach-Object { Get-Content -LiteralPath $_.FullName -Raw -Encoding UTF8 }) -join [Environment]::NewLine
$rust = (Get-ChildItem -LiteralPath (Join-Path $launcher '../crates/wsm-launcher/src') -Filter '*.rs' |
    ForEach-Object { (Get-Content -LiteralPath $_.FullName -Raw -Encoding UTF8) -split '#\[cfg\(test\)\]' | Select-Object -First 1 }) -join [Environment]::NewLine
if (($cpp + $rust) -cmatch '"(?:[^"\\\r\n]|\\.)*[\u3400-\u9fff][^"\r\n]*"') { throw "Hard-coded UI string $($Matches[0])" }
$setter = "(?:(?:\.(?:$visible)|\b(?:message|dialog|title))\s*\(|(?:SetName|SetToolTip)\([^,]*,)"
if ($cpp -cmatch ($setter + '\s*(?:box_value\(|hstring\{)?\s*L?"[^"]+"')) {
    throw "Literal UI assignment $($Matches[0])"
}

# Direct lookups, conditional resource names, menu builders and accessibility labels.
foreach ($call in [regex]::Matches($cpp, '\btr\(((?:[^();]|\([^()]*\))*)\)|auto stopped\s*=\s*([^;]+)')) {
    $expr = $call.Groups[1].Value + $call.Groups[2].Value
    foreach ($name in [regex]::Matches($expr, '(?:^|[?:])\s*L"(\w+)"(?!\s*\+)')) {
        Assert-ResourceReference $name.Groups[1].Value
    }
}
foreach ($m in [regex]::Matches($cpp, '\b(?:group\(|(?:label|action|toggle)\(\w+\s*,)\s*L"(\w+)"')) {
    Assert-ResourceReference $m.Groups[1].Value
}
foreach ($loop in [regex]::Matches($cpp, 'for \(auto key : \{([^}]+)\}\)\s*\{[^{}]*?tr\(key\)')) {
    foreach ($m in [regex]::Matches($loop.Groups[1].Value, 'L"(\w+)"')) { Assert-ResourceReference $m.Groups[1].Value }
}
foreach ($m in [regex]::Matches($cpp, '(?s)\bformat\(\s*L"(\w+)"\s*,\s*\{(.*?)\}\s*\)')) {
    $values = $m.Groups[2].Value -replace '"(?:\\.|[^"\\])*"', 'x'
    while ($values -match '\([^()]*\)') { $values = $values -replace '\([^()]*\)', '' }
    Assert-ResourceReference $m.Groups[1].Value ($values -split ',').Count
}

# Stage_ and Error_ are assembled at runtime from the C++ and Rust protocols.
$protocol = $cpp + $rust
foreach ($m in [regex]::Matches($protocol, '(?:\b(?:report|stage)\(|"stage"\s*:|InstallStage::\w+\s*=>)\s*L?"(\w+)"')) {
    Assert-ResourceReference ('Stage_' + $m.Groups[1].Value)
}
foreach ($m in [regex]::Matches($protocol, '\b(?:error|runtime_error|fail|invalid|problem|Err|ok_or|map_err)\(([^();]*)\)')) {
    foreach ($name in [regex]::Matches($m.Groups[1].Value, '"([a-z0-9_]+)"')) {
        Assert-ResourceReference ('Error_' + $name.Groups[1].Value)
    }
}
if (!$used.Count) { throw 'No resource references found' }
Write-Output "Checked $($arity.Count) resources and $($used.Count) distinct references."
