# Prints the UI Automation tree of a running spike window (what a screen reader gets).
# Usage: pwsh tools/uia.ps1 -ProcessId <pid> [-MaxName 150]
param([Parameter(Mandatory)][int]$ProcessId, [int]$MaxName = 150)
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
$cond = New-Object System.Windows.Automation.PropertyCondition([System.Windows.Automation.AutomationElement]::ProcessIdProperty, $ProcessId)
$win = [System.Windows.Automation.AutomationElement]::RootElement.FindFirst([System.Windows.Automation.TreeScope]::Children, $cond)
if (-not $win) { Write-Output "no window for process $ProcessId"; exit 1 }
$walker = [System.Windows.Automation.TreeWalker]::RawViewWalker
function Show-Node($el, $depth) {
    $name = ($el.Current.Name -replace "`r?`n", ' / ')
    if ($name.Length -gt $MaxName) { $name = $name.Substring(0, $MaxName) + '...' }
    $type = $el.Current.ControlType.ProgrammaticName -replace 'ControlType\.', ''
    Write-Output ((' ' * (2 * $depth)) + "$type '$name'")
    $child = $walker.GetFirstChild($el)
    while ($child) { Show-Node $child ($depth + 1); $child = $walker.GetNextSibling($child) }
}
Show-Node $win 0
