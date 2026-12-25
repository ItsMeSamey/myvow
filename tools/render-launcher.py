"""Render Android launcher resources from the same paths as the Qt icon."""
from pathlib import Path
import subprocess
import xml.etree.ElementTree as ET

root = Path(__file__).resolve().parents[1]
res = root / "android/app/src/main/res"
icon = root / "qt/myvow.svg"
background, head, eye, *waves = ET.parse(icon).getroot()
foreground = ['''<vector xmlns:android="http://schemas.android.com/apk/res/android"
    android:width="108dp" android:height="108dp"
    android:viewportWidth="108" android:viewportHeight="108">
    <group android:scaleX="0.64" android:scaleY="0.64"
        android:translateX="23.28" android:translateY="23.28">''']
for shape in [head, *waves]:
    d = shape.get("d") + (eye.get("d") if shape is head else "")
    foreground.append(f'''        <path android:fillColor="@color/reverb_brand_surface_main" android:fillType="evenOdd"
            android:pathData="{d}" />''')
foreground.extend(["    </group>", "</vector>", ""])
(res / "drawable/ic_launcher_foreground.xml").write_text("\n".join(foreground))
for qualifier, size in zip(["mdpi", "hdpi", "xhdpi", "xxhdpi", "xxxhdpi"], [48, 72, 96, 144, 192]):
    png = subprocess.check_output(["rsvg-convert", "-w", str(size), str(icon)])
    for name in ("ic_launcher", "ic_launcher_round"):
        (res / f"mipmap-{qualifier}/{name}.png").write_bytes(png)

# Use the same grain, opacity and surface as Reverb's Android layer-list.
from base64 import b64encode
tile = root / ".dependencies/kotlin-ui-effective/applications/reverb/src/main/res/drawable-nodpi/reverb_brand_grain_tile.png"
grain = b64encode(tile.read_bytes()).decode("ascii")
svg = icon.read_text().replace("<svg ", '<svg xmlns:xlink="http://www.w3.org/1999/xlink" ')
plate = f"""<defs><pattern id="grain" width="12" height="12" patternUnits="userSpaceOnUse">
<image width="12" height="12" opacity="0.5" xlink:href="data:image/png;base64,{grain}"/>
</pattern></defs><rect width="96" height="96" fill="url(#grain)"/>"""
svg = svg.replace("/>", "/>" + plate, 1)
subprocess.run(["rsvg-convert", "-w", "512", "-o", str(icon.with_suffix(".png"))],
               input=svg.encode(), check=True)
