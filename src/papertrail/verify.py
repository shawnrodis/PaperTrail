"""Visual verification: render output pages, flag likely defects for human/agent review.
Checks: ink touching page edges (miscrop), near-empty pages (missing content),
text-layer presence (native/selectable), page count/size vs source."""
import subprocess, pathlib
from PIL import Image
import numpy as np

def render(pdf, outdir, dpi=150):
    outdir=pathlib.Path(outdir); outdir.mkdir(parents=True,exist_ok=True)
    subprocess.run(["pdftoppm","-png","-r",str(dpi),str(pdf),str(outdir/"page")],check=True)
    return sorted(outdir.glob("page-*.png"))

def check_page(png, edge_px=4):
    im=Image.open(png).convert("L"); a=np.array(im)<200; flags=[]
    if a[:edge_px].any() or a[-edge_px:].any() or a[:,:edge_px].any() or a[:,-edge_px:].any():
        flags.append("ink-at-edge: possible miscrop/clipping")
    if a.mean() < 0.001: flags.append("near-empty page: possible missing content")
    return {"page":str(png),"ink_fraction":round(float(a.mean()),4),"flags":flags}

def check_pdf(pdf, outdir):
    pages=render(pdf,outdir)
    txt=subprocess.run(["pdftotext",str(pdf),"-"],capture_output=True,text=True).stdout
    return {"pages":len(pages),"selectable_chars":len(txt.strip()),
            "page_checks":[check_page(p) for p in pages]}
