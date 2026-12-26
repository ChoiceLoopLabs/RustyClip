param([string]$WheelArchive,[string]$ModelArchive)
# Local-only explicit provisioning from upstream; no Python install or cloud recognition.
# Run beside the private RustyClip candidate. Refuses to replace an existing VoicePack.
$ErrorActionPreference='Stop'
$root=[IO.Path]::GetFullPath($PSScriptRoot);$dest=Join-Path $root 'VoicePack'
if(Test-Path -LiteralPath $dest){throw 'VoicePack already exists; existing files were not changed.'}
$work=Join-Path $root ('.voicepack-setup-'+[guid]::NewGuid().ToString('N'))
$stage=Join-Path $work 'VoicePack';New-Item -ItemType Directory -Path $stage|Out-Null
$wheelUrl='https://files.pythonhosted.org/packages/c0/4c/deb0861f7da9696f8a255f1731bb73e9412cca29c4b3888a3fcb2a930a59/vosk-0.3.45-py3-none-win_amd64.whl'
$modelUrl='https://alphacephei.com/vosk/models/vosk-model-small-en-us-0.15.zip'
$wheelHash='6994ddc68556c7e5730c3b6f6bad13320e3519b13ce3ed2aa25a86724e7c10ac'
$modelHash='30f26242c4eb449f948e42cb302dd7a686cb29a3423a8367f99ff41780942498'
$downloaded=@()
if(!$WheelArchive){$WheelArchive=Join-Path $work 'official-vosk.whl';Invoke-WebRequest -Uri $wheelUrl -OutFile $WheelArchive -TimeoutSec 120;$downloaded+=$WheelArchive}
if(!$ModelArchive){$ModelArchive=Join-Path $work 'official-model.zip';Invoke-WebRequest -Uri $modelUrl -OutFile $ModelArchive -TimeoutSec 120;$downloaded+=$ModelArchive}
$WheelArchive=(Resolve-Path -LiteralPath $WheelArchive).Path;$ModelArchive=(Resolve-Path -LiteralPath $ModelArchive).Path
if((Get-Item -LiteralPath $WheelArchive).Length -ne 13997596 -or (Get-FileHash -LiteralPath $WheelArchive -Algorithm SHA256).Hash -ne $wheelHash){throw 'Official wheel checksum or size did not match; nothing installed.'}
if((Get-FileHash -LiteralPath $ModelArchive -Algorithm SHA256).Hash -ne $modelHash){throw 'Official model checksum did not match; nothing installed.'}
$pins=@(
    @{name='bin/libgcc_s_seh-1.dll';size=606425;hash='201bf8a54ebb490f93ea4beb20740a483bf67036b90b5720f32d0c746a72d1e9'}
    @{name='bin/libstdc++-6.dll';size=26619146;hash='a1d96a848a567d7657e152cfe92e2fd62da412968cc11ec8bdb04bf20ebc5747'}
    @{name='bin/libvosk.dll';size=26447872;hash='9331c2f6a32cf77141af27c9750e79532718f51bbc2e3cea3c60f14ca4251e4e'}
    @{name='bin/libwinpthread-1.dll';size=366907;hash='92caeb8a4ea281c674003462a233f3b445b685b0a6f93eb11254feda2dda9cde'}
    @{name='model/am/final.mdl';size=15962575;hash='75370a0137f9daf8f469dedd7daa4513ae7a621f03240c6e512e2b50b656a7b6'}
    @{name='model/conf/mfcc.conf';size=131;hash='1e2228006d01d805ad1c267fee9f79709ca87ac51bd82b0e3f5c69ba543f0fc4'}
    @{name='model/conf/model.conf';size=290;hash='8f14cb1eeb07c762c371db648c6be688d347236155ca0f64fb13b6567a8ce81f'}
    @{name='model/graph/disambig_tid.int';size=102;hash='9ad87cc166d0998f08f758f47a6223a120dfffcbee805c4849c3aa5e6bb3c0fc'}
    @{name='model/graph/Gr.fst';size=24013795;hash='023c8b7e30704a9e37765c635c252e608a02f361235bf94abdcf2a5225d85b20'}
    @{name='model/graph/HCLr.fst';size=22416994;hash='5caafba3081e1646545ac6bff0dd7a318e53dcbdc86f237909ce1d2ac1293d34'}
    @{name='model/graph/phones/word_boundary.int';size=1761;hash='da199d9c991e0e84681ddbb34627b915b26302d50a8fdaa23c51e2bc3a50b5c3'}
    @{name='model/ivector/final.dubm';size=168048;hash='8c5d7dd69d2122313baaf19f61f35dd3fa18b70c62ac0687e311e1c46e6daca7'}
    @{name='model/ivector/final.ie';size=8288887;hash='3f37faf90c375b9e4740b569398b5829ed9cc07d19be6d441f72c3b71d7efcc6'}
    @{name='model/ivector/final.mat';size=44975;hash='ddd83586dc5f928cda8738b922c85ffe38fc789cb5f9151a712ca12f37265382'}
    @{name='model/ivector/global_cmvn.stats';size=1080;hash='33be09afcc80059847a275c3d043b51f1ab954c7c2438ddbbf4745e8ba144ff9'}
    @{name='model/ivector/online_cmvn.conf';size=95;hash='a2f3571754b64297cb7efb2e7ca3df61995c5a45fcbb97188f90613552bb2dfe'}
    @{name='model/ivector/splice.conf';size=35;hash='9f0c5f7c82d18eaf25d8bce470efa9f7741f88411fe428774bc0a9bb69a24756'}
    @{name='model/README';size=199;hash='c0cf286e4f7783306c5f6469b37db69228fb16803b03cae661edb2d7bba64ebb'}
)
Add-Type -AssemblyName System.IO.Compression.FileSystem
$w=[IO.Compression.ZipFile]::OpenRead($WheelArchive);$m=[IO.Compression.ZipFile]::OpenRead($ModelArchive)
try{foreach($pin in $pins){
 $relative=$pin.name; $target=Join-Path $stage $relative.Replace('/','\');$full=[IO.Path]::GetFullPath($target)
 if(!$full.StartsWith($stage+[IO.Path]::DirectorySeparatorChar,[StringComparison]::OrdinalIgnoreCase)){throw 'Invalid target path.'}
 if($relative.StartsWith('bin/')){$archive=$w;$entryName='vosk/'+$relative.Substring(4)}else{$archive=$m;$entryName='vosk-model-small-en-us-0.15/'+$relative.Substring(6)}
 $entries=@($archive.Entries|Where-Object FullName -ceq $entryName);if($entries.Count -ne 1 -or $entries[0].Length -ne $pin.size){throw 'Invalid or missing pinned archive object.'}
 $parent=Split-Path -Parent $target;New-Item -ItemType Directory -Path $parent -Force|Out-Null
 $input=$entries[0].Open();$output=[IO.File]::Open($target,[IO.FileMode]::CreateNew,[IO.FileAccess]::Write,[IO.FileShare]::None);try{$input.CopyTo($output)}finally{$output.Dispose();$input.Dispose()}
 if((Get-FileHash -LiteralPath $target -Algorithm SHA256).Hash -ne $pin.hash){throw 'Pinned installed object checksum did not match.'}
 }}finally{$w.Dispose();$m.Dispose()}
if(Test-Path -LiteralPath $dest){throw 'VoicePack appeared during setup; refusing overwrite.'}
if((Split-Path -Parent ([IO.Path]::GetFullPath($dest))) -ne $root){throw 'Invalid destination.'}
Move-Item -LiteralPath $stage -Destination $dest
foreach($file in $downloaded){if([IO.Path]::GetFullPath($file).StartsWith($work+[IO.Path]::DirectorySeparatorChar,[StringComparison]::OrdinalIgnoreCase)){Remove-Item -LiteralPath $file}}
if(@(Get-ChildItem -LiteralPath $work -Force).Count -eq 0){Remove-Item -LiteralPath $work}
Write-Output 'Verified official-direct VoicePack installed for local use. No global installation. Restart RustyClip or refresh microphones after enabling voice clipping.'
Write-Output 'Do not redistribute the VoicePack until all upstream model, runtime license notices and source obligations have been reviewed.'
