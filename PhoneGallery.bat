@echo off
chcp 65001 >nul
cd /d "%~dp0"
python -c "import comtypes, segno" 2>nul || (
  echo Устанавливаю зависимости...
  python -m pip install --user -r requirements.txt
)
start "" pythonw app.py
