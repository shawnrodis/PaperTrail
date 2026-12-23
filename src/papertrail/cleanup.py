"""Scan cleanup: grayscale, deskew hook, threshold, despeckle, crop extraction.
Pure Pillow/numpy so it runs anywhere; no GPU needed."""
from PIL import Image, ImageFilter
import numpy as np

def load_page(path): return Image.open(path).convert("L")
def threshold(im, t=225): return im.point(lambda p: 0 if p < t else 255)
def despeckle(im, min_blob=3):
    """Remove isolated ink specks smaller than min_blob px (4-connectivity flood via numpy scan)."""
    a = np.array(im) < 128; seen = np.zeros_like(a); out = a.copy()
    h, w = a.shape
    for y in range(h):
        for x in range(w):
            if a[y, x] and not seen[y, x]:
                stack=[(y,x)]; seen[y,x]=True; blob=[]
                while stack:
                    cy,cx=stack.pop(); blob.append((cy,cx))
                    for dy,dx in ((1,0),(-1,0),(0,1),(0,-1)):
                        ny,nx=cy+dy,cx+dx
                        if 0<=ny<h and 0<=nx<w and a[ny,nx] and not seen[ny,nx]:
                            seen[ny,nx]=True; stack.append((ny,nx))
                if len(blob) < min_blob:
                    for by,bx in blob: out[by,bx]=False
    return Image.fromarray(np.where(out,0,255).astype(np.uint8))
def clean_crop(im, box_frac, angle=0.0, thresh=225):
    """box_frac=(x0,y0,x1,y1) in 0..1. Returns cleaned line-art crop for embedding."""
    if angle: im = im.rotate(angle, resample=Image.BICUBIC, fillcolor=255)
    w,h = im.size
    box = tuple(int(box_frac[i]*(w if i%2==0 else h)) for i in range(4))
    return threshold(im.crop(box), thresh)
def ink_bbox(im, thresh=200):
    a = np.array(im) < thresh
    ys,xs = np.where(a)
    return None if len(xs)==0 else (int(xs.min()),int(ys.min()),int(xs.max()),int(ys.max()))
