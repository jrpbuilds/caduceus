$ErrorActionPreference = 'Stop'

# Even without captured streams, JUnit failure messages can contain test output.
$junit = "$PWD/target/nextest/ci/junit.xml"
$xml = [System.Xml.XmlDocument]::new()
try {
    # XmlReader prohibits DTDs by default.
    $reader = [System.Xml.XmlReader]::Create($junit)
    try { $xml.Load($reader) } finally { $reader.Dispose() }
    $cases = $xml.SelectNodes('/testsuites/testsuite/testcase[not(skipped)]')
} catch {
    $cases = @()
} finally {
    # Keep the raw report out of the target cache.
    if (Test-Path -LiteralPath $junit -PathType Leaf) { Remove-Item -LiteralPath $junit }
}

$retries = $failed = 0
$details = @(foreach ($case in $cases) {
    # Nextest records prior failures for a recovered case and reruns for a permanent failure.
    $count = $case.SelectNodes('flakyFailure|flakyError|rerunFailure|rerunError').Count
    if ($case.SelectSingleNode('failure|error')) {
        $failed++
        $final = 'FAIL'
    } elseif ($count) {
        $final = 'PASS'
    } else {
        continue
    }
    $retries += $count
    $id = $case.GetAttribute('classname') + ' ' + $case.GetAttribute('name')
    $id = $id -replace '[^\w:./ -]', '_'
    "    $id  $('FAIL -> ' * $count)$final"
})

$summary = if ($cases.Count) {
    "Nextest · Tests $($cases.Count) · First-attempt failures $($details.Count) · " +
        "Retries $retries · Final passes $($cases.Count - $failed) · Final failures $failed"
} else {
    'Nextest ran but the JUnit report is missing, empty or invalid.'
}

$path = [System.IO.Directory]::CreateTempSubdirectory().FullName + '/nextest-results.txt'
@($summary, '') + $details | Set-Content -LiteralPath $path
"path=$path" >> $env:GITHUB_OUTPUT
Get-Content -LiteralPath $path -TotalCount 22 >> $env:GITHUB_STEP_SUMMARY
if ($details.Count -gt 20) { "Full list in the nextest artifact." >> $env:GITHUB_STEP_SUMMARY }
if (!$cases.Count) { throw $summary }
