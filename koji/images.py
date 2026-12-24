"""Explicit clipboard reads for interactive drafts only."""
from base64 import b64encode
import os
import shutil
import subprocess


_WINDOWS = '''
Add-Type -AssemblyName System.Windows.Forms
$image = [Windows.Forms.Clipboard]::GetImage()
if (!$image) { exit 1 }
$buffer = New-Object IO.MemoryStream
$image.Save($buffer, [Drawing.Imaging.ImageFormat]::Png)
$buffer.WriteTo([Console]::OpenStandardOutput())
'''


def clipboard_png():
    commands = []
    if os.name == 'nt' or os.getenv('WSL_DISTRO_NAME') or os.getenv('WSL_INTEROP') or 'microsoft' in os.uname().release.lower():
        commands.append(['powershell.exe', '-NoProfile', '-NonInteractive', '-STA', '-Command', _WINDOWS])
    if os.getenv('WAYLAND_DISPLAY'):
        commands.append(['wl-paste', '--no-newline', '--type', 'image/png'])
    if os.getenv('DISPLAY'):
        commands.append(['xclip', '-selection', 'clipboard', '-t', 'image/png', '-o'])
    for command in commands:
        if not shutil.which(command[0]):
            continue
        try:
            data = subprocess.run(command, stdin=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                  stdout=subprocess.PIPE, timeout=5, check=True).stdout
        except (OSError, subprocess.SubprocessError):
            continue
        if data.startswith(b'\x89PNG\r\n\x1a\n'):
            if len(data) > 10 * 1024 * 1024:
                raise ValueError('Screenshot exceeds 10 MiB. Crop it and try again.')
            return data
    raise ValueError('No PNG found. Copy a screenshot and check wl-paste, xclip or WSL PowerShell.')


def prompt_text(content):
    if isinstance(content, str):
        return content
    return '\n'.join(part['text'] for part in content if part['type'] == 'input_text')


class Attachments:
    def __init__(self):
        self.pending = {}
        self.number = 0

    def paste(self):
        png = clipboard_png()
        self.number += 1
        marker = f'[Image #{self.number}]'
        self.pending[marker] = 'data:image/png;base64,' + b64encode(png).decode('ascii')
        return marker + ' '

    def submit(self, text):
        images = [{'type': 'input_image', 'image_url': url}
                  for marker, url in self.pending.items() if marker in text]
        self.pending.clear()
        if images:
            return [{'type': 'input_text', 'text': text}, *images]
        return text
