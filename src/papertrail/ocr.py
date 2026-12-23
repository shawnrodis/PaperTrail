"""Text extraction fallback ladder (best first):
1. Embedded text layer already in the PDF (pdftotext) - free, exact-ish.
2. Local Ollama vision model on Shawn's PC (design target; qwen2.5-vl / llama3.2-vision
   class) - reads layout, tables, part labels. POST {host}/api/chat with base64 PNG.
3. Tesseract if installed.
4. Manual transcription spec (what the Winsome prototype used, verified visually).
Every rung returns text + source so the verifier can flag low-trust text."""
import base64, io, json, shutil, subprocess, urllib.request

def embedded_text(pdf_path):
    if not shutil.which("pdftotext"): return None
    r = subprocess.run(["pdftotext","-layout",str(pdf_path),"-"],capture_output=True,text=True)
    return r.stdout if r.returncode==0 and r.stdout.strip() else None

def ollama_vision(png_bytes, prompt, host="http://127.0.0.1:11434", model="qwen2.5vl", timeout=180):
    """Vision extraction on the user's own machine. Raises if Ollama/model unavailable;
    caller falls through the ladder. Never sends data off-device by default (localhost)."""
    body = {"model":model,"stream":False,"messages":[{"role":"user","content":prompt,
            "images":[base64.b64encode(png_bytes).decode()]}]}
    req = urllib.request.Request(host+"/api/chat", data=json.dumps(body).encode(),
                                 headers={"Content-Type":"application/json"})
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.load(r)["message"]["content"]

def tesseract(png_path):
    if not shutil.which("tesseract"): return None
    r = subprocess.run(["tesseract",str(png_path),"stdout"],capture_output=True,text=True)
    return r.stdout if r.returncode==0 else None

def extract(pdf_path, page_png=None, prompt="Transcribe all text with layout."):
    if (t:=embedded_text(pdf_path)): return t,"embedded-text"
    if page_png:
        try: return ollama_vision(open(page_png,'rb').read(),prompt),"ollama-vision"
        except Exception: pass
        if (t:=tesseract(page_png)): return t,"tesseract"
    return None,"manual-spec-required"
