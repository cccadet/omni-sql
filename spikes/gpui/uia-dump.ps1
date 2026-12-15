param([int]$ProcessId)
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
$A = [System.Windows.Automation.AutomationElement]
$cond = New-Object System.Windows.Automation.PropertyCondition($A::ProcessIdProperty, $ProcessId)
$win = $A::RootElement.FindFirst([System.Windows.Automation.TreeScope]::Children, $cond)
if (-not $win) { "no UIA window for pid $ProcessId"; exit }
"window: name=[$($win.Current.Name)] type=$($win.Current.ControlType.ProgrammaticName)"
$all = $win.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
"descendants exposed to UIA: $($all.Count)"
$all | Group-Object { $_.Current.ControlType.ProgrammaticName } | Sort-Object Count -Descending | Select-Object -First 12 | ForEach-Object { "  $($_.Name): $($_.Count)" }
"sample named elements:"
$all | Where-Object { $_.Current.Name } | Select-Object -First 15 | ForEach-Object { "  [$($_.Current.ControlType.ProgrammaticName)] $($_.Current.Name)" }
$edit = $all | Where-Object { $_.Current.ControlType -eq [System.Windows.Automation.ControlType]::Edit -or $_.Current.ControlType -eq [System.Windows.Automation.ControlType]::Document } | Select-Object -First 1
if ($edit) {
  "editor element: [$($edit.Current.ControlType.ProgrammaticName)] name=[$($edit.Current.Name)]"
  $pats = $edit.GetSupportedPatterns() | ForEach-Object { $_.ProgrammaticName }; "  patterns: $($pats -join ', ')"
  try { $v = $edit.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern).Current.Value; "  value (first 60): $($v.Substring(0, [Math]::Min(60, $v.Length)))" } catch {}
  try { $t = $edit.GetCurrentPattern([System.Windows.Automation.TextPattern]::Pattern).DocumentRange.GetText(60); "  text (first 60): $t" } catch {}
}
$grid = $all | Where-Object { $_.Current.ControlType -eq [System.Windows.Automation.ControlType]::Table -or $_.Current.ControlType -eq [System.Windows.Automation.ControlType]::DataGrid } | Select-Object -First 1
if ($grid) {
  "grid element: [$($grid.Current.ControlType.ProgrammaticName)] name=[$($grid.Current.Name)] patterns: $(($grid.GetSupportedPatterns() | ForEach-Object { $_.ProgrammaticName }) -join ', ')"
  try { $g = $grid.GetCurrentPattern([System.Windows.Automation.GridPattern]::Pattern).Current; "  GridPattern rows=$($g.RowCount) cols=$($g.ColumnCount)" } catch {}
}
