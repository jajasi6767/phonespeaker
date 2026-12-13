@echo off
rem Builds PhoneSpeaker.exe with the C# compiler that comes with Windows (.NET Framework 4.x).
rem Nothing to download or install.
setlocal
cd /d "%~dp0"

set "CSC=%WINDIR%\Microsoft.NET\Framework64\v4.0.30319\csc.exe"
if not exist "%CSC%" set "CSC=%WINDIR%\Microsoft.NET\Framework\v4.0.30319\csc.exe"
if not exist "%CSC%" (
  echo Could not find csc.exe from .NET Framework 4.x.
  exit /b 1
)

"%CSC%" /nologo /target:exe /optimize+ /out:PhoneSpeaker.exe /resource:player.html,player.html PhoneSpeaker.cs
if errorlevel 1 exit /b 1
echo Built PhoneSpeaker.exe
