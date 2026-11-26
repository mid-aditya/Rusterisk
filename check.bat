@echo off
echo Starting cargo check...
C:\Users\frost\.cargo\bin\cargo.exe check -p pbx-media > check_output.txt 2>&1
echo Cargo check completed with exit code %ERRORLEVEL%
dir check_output.txt
