from PIL import Image, ImageOps, ImageFilter
from reportlab.pdfgen import canvas
from reportlab.lib.utils import ImageReader
from reportlab.pdfbase import pdfmetrics
from reportlab.pdfbase.ttfonts import TTFont
from reportlab.lib.colors import black, white
import textwrap, os

BASE=os.path.expanduser('~/workspace/winsome-manual')
OUT=os.path.expanduser('~/workspace/your_files/Winsome_Wood_Nightstand_Manual-PaperTrail-prototype.pdf')
os.makedirs(os.path.dirname(OUT),exist_ok=True)
pdfmetrics.registerFont(TTFont('LS','/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf'))
pdfmetrics.registerFont(TTFont('LSB','/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf'))
pdfmetrics.registerFont(TTFont('LSI','/usr/share/fonts/truetype/liberation/LiberationSans-Italic.ttf'))
pdfmetrics.registerFont(TTFont('LSBI','/usr/share/fonts/truetype/liberation/LiberationSans-BoldItalic.ttf'))
W,H=792,513

def clean_crop(page, box, angle=0, thresh=225):
    im=Image.open(f'{BASE}/src-{page}.png').convert('L')
    if angle: im=im.rotate(angle,resample=Image.BICUBIC,fillcolor=255)
    w,h=im.size
    x0,y0,x1,y1=[int(box[0]*w),int(box[1]*h),int(box[2]*w),int(box[3]*h)]
    im=im.crop((x0,y0,x1,y1))
    im=im.point(lambda p: 0 if p<thresh else 255)
    return ImageReader(im)

def T(c,s,x,y,size=8,font='LS',align='left'):
    c.setFont(font,size); c.setFillColor(black)
    if align=='left': c.drawString(x,y,s)
    elif align=='right': c.drawRightString(x,y,s)
    else: c.drawCentredString(x,y,s)

def wrap(c,s,x,y,width,size=7.5,font='LS',leading=None,align='left'):
    leading=leading or size*1.18
    # greedy by pixel width
    words=s.split(); lines=[]; cur=''
    for wd in words:
        t=(cur+' '+wd).strip()
        if pdfmetrics.stringWidth(t,font,size)<=width or not cur: cur=t
        else: lines.append(cur);cur=wd
    if cur:lines.append(cur)
    for i,l in enumerate(lines):
        T(c,l,x if align=='left' else x+width/2,y-i*leading,size,font,align)
    return y-len(lines)*leading

def rect(c,x,y,w,h,lw=0.8,fill=None):
    c.setLineWidth(lw);c.setStrokeColor(black)
    if fill is not None:
        c.setFillColor(fill);c.rect(x,y,w,h,stroke=1,fill=1);c.setFillColor(black)
    else:c.rect(x,y,w,h,stroke=1,fill=0)

def line(c,x1,y1,x2,y2,lw=0.7):
    c.setLineWidth(lw);c.setStrokeColor(black);c.line(x1,y1,x2,y2)

def footer(c):
    T(c,'© Feb. 2018  Winsome Trading, Inc.  All rights reserved.  Printed in Thailand  -  Tous droits réservés.  Imprimé en Thaïlande  -  Todos los derechos están reservados.  Impresa en Tailandia',38,14,5.2)
    T(c,'W/Assembly/AI94922_R3   DWG #1642-04-R3',754,14,5.2,'LS','right')

def header2(c,page):
    T(c,f'Page {page} of 3',754,492,7,'LSI','right')
    rect(c,38,462,716,22,0.8); line(c,150,462,150,484,0.8)
    T(c,'Item',44,476,6);T(c,'No.',44,468,6);T(c,'94922',72,467,15,'LSB');T(c,'R3',122,467,10,'LSB')
    T(c,"Assembly Instructions - Instructions d'assemblage - Instrucciones de ensamblaje",452,469,10,'LSBI','center')
    line(c,38,458,754,458,1.2)

c=canvas.Canvas(OUT,pagesize=(W,H))
c.setTitle('Winsome Wood Night Stand Assembly Manual')
c.setAuthor('Winsome Trading, Inc.')
c.setSubject('Item No. 94922 R3 Night Stand Assembly Instructions')

# ---------- PAGE 1 ----------
T(c,'Page 1 of 3',754,497,7,'LSI','right')
c.drawImage(clean_crop(1,(0.062,0.038,0.286,0.092),0.3,170),38,462,width=198,height=30,mask='auto')
T(c,'WINSOME TRADING, INC.',248,486,6.5)
T(c,'Main Office: 16111 Woodinville Redmond Road N.E. Woodinville, WA 98072 USA',248,478,6)
T(c,'Canadian Office: 108-8116 Alexander Road, Delta, BC V4G 1G7, CANADA',248,470,6)
T(c,'Fax: 425-483-4141',754,484,11,'LSB','right')
T(c,'Email: replacement@winsomewood.com',754,468,11,'LSB','right')
line(c,38,460,754,460,1.4)
banner=('To receive free replacement, Control No. and Proof-of-Purchase from an authorized dealer/retailer MUST be provided with request within 60 days from date of purchase.  '
'Pour obtenir un remplacement gratuit, le numéro de contrôle et la preuve d’achat auprès d’un concessionnaire/magasin autorisé DOIVENT être fournis avec une demande soumise dans les 60 jours suivant la date d’achat.  '
'Para recibir un reemplazo gratis, # de Control y prueba de compra de un comerciante/vendedor autorizado, DEBE ser recibido dentro de 60 días desde la fecha de compra.')
wrap(c,banner,40,450,712,6.7,'LSB',8)
line(c,38,424,754,424,0.8)
# item / title / important
rect(c,38,392,420,32,1);line(c,150,392,150,424,1)
T(c,'Item',44,414,7);T(c,'No.',44,402,7);T(c,'94922',68,399,18,'LSB');T(c,'R3',128,399,10,'LSB')
# fix overlap: R3 inside? redraw white
c.setFillColor(white);c.rect(126,396,23,24,stroke=0,fill=1);c.setFillColor(black);T(c,'R3',128,399,10,'LSB')
T(c,'Night Stand - Table de nuit - Buró',160,402,13,'LSB')
rect(c,458,300,296,124,1)
T(c,'IMPORTANT!-IMPORTANT!-IMPORTANTE!',462,410,12.5,'LSB')
wrap(c,'Please provide Control No. to ensure replacement parts properly fit unit on hand',462,398,288,7.3,'LS',8.6)
wrap(c,'Fournir N° de contrôle pour assurer que les pièces de rechange s’adaptent correctement à l’unité en question.',462,380,288,7.3,'LS',8.6)
wrap(c,'Favor de proporcionar el numero de control para garantizar que las piezas de reemplazo ajuste correctame su producto.',462,356,288,7.3,'LS',8.6)
T(c,'Control No.',462,326,11,'LSB');T(c,'N° de contrôle',462,314,11,'LSB');T(c,'# de control',462,302,11,'LSB')
T(c,'R3 -',565,310,20,'LSB');T(c,'039429-DI',620,312,13,'LSB')
# left instructions
y=384
for head,body in [
('Missing parts request:','To obtain replacement part(s), fill in quantity in the “missing” box under the “Parts List” section. Complete contact and shipping information in address box accurately and clearly. Please allow 7-14 days for delivery.'),
('Demande de pièces manquantes:','Pour obtenir une (des) pièce(s) de remplacement, remplissez la case « manquant » sous la section « Liste des pièces ». Fournissez vos coordonnées et informations d’expédition dans la case Adresse de manière claire et précise. La livraison aura lieu dans un délai de 7 à 14 jours.'),
('Petición de partes perdidas:','Para obtener parte(s) de reemplazo, llené en numero la cantidad en el cuadro de “missing” debajo de “Lista de partes” seccion. Llené su informacion de contacto y envio en el cuadro de direccion clara y correcta. Por favor permita 7-14 dias para envio.')]:
    T(c,head,40,y,7.5,'LS');y-=9
    y=wrap(c,body,40,y,412,7.2,'LS',8.4)-3
# reason box
rect(c,38,206,420,58,0.8);line(c,38,250,458,250,0.6);line(c,190,206,190,250,0.6)
T(c,'Reason of replacement part(s) - Raison de(s) pièce(s) de remplacement - Razón del reemplazo la parte(s):',42,254,6.7)
for i,s in enumerate(['Missing/Manquant/Ausente','Damaged/Endommagé/Dañado','Not Fit/Ne rentre pas/No ajusta','Other/Autre/Otro:']):
    yy=240-i*10;rect(c,44,yy-1,7,7,0.7);T(c,s,55,yy,7)
T(c,'Provide Details/Fournir des détails/Proporcionar detalles:',196,240,7)
line(c,196,226,452,226,0.6);line(c,196,212,452,212,0.6)
# address lines
for yy,label in [(282,'Name - Nom - Nombre'),(258,'Address - Adresse - Dirección'),(234,'City/State/Zip - Ville/Province/Code postal - Cuidad/Estado/Zona Postal')]:
    line(c,462,yy,754,yy,0.7);T(c,label,608,yy-9,6.5,'LS','center')
line(c,462,210,610,210,0.7);T(c,'Phone - Téléphone - Teléfono',536,201,6.5,'LS','center')
line(c,625,210,754,210,0.7);T(c,'Email',690,201,6.5,'LS','center')
T(c,'* Screw Driver is required and not included in the package.',40,192,6.8,'LSB')
T(c,'* Un tournevis est nécessaire mais n’est pas inclus avec cet ensemble.',40,184,6.8,'LSB')
T(c,'* Se requiere desarmador de cruz y no viene incluido.',40,176,6.8,'LSB')
T(c,'Parts List - Liste des pièces - Lista de partes',430,190,9,'LSB','center')

parts=[
('A','Table Top','Dessus de table','Superficie de mesa','1',(0.085,0.62,0.24,0.725)),
('B','Drawer','Tiroir','Cajon','1',(0.255,0.63,0.39,0.715)),
('C','Leg','Pied','Pata','4',(0.41,0.62,0.59,0.70)),
('D','Shelf','Étagère','Estante','1',(0.62,0.635,0.76,0.70)),
('G','Tension Ring','Anneau de tension','Anillo tensor','8',(0.192,0.842,0.238,0.862)),
('H','Screw*(Phillips)','Vis*(Phillips)','Tornillo*(Phillips)','4',(0.365,0.835,0.43,0.87)),
('I','Knob','Bouton','Perilla','1',(0.498,0.838,0.532,0.878)),
('J','Bolt*(Knob)','Cheville*(bouton)','Tornillo de metal*(perilla)','1',(0.705,0.838,0.748,0.872)),
]
# A-D drawings above boxes
for idx,p in enumerate(parts[:4]):
    x=38+idx*148
    c.drawImage(clean_crop(1,p[5],0),x+8,118,width=132,height=48,mask='auto',preserveAspectRatio=True,anchor='c')
for idx,p in enumerate(parts):
    if idx<4:x=38+idx*148;y=72
    else:x=38+(idx-4)*148;y=24
    rect(c,x,y,142,44,0.8);rect(c,x,y+22,24,22,0.8,black)
    c.setFillColor(white);c.setFont('LSB',13);c.drawCentredString(x+12,y+28,p[0]);c.setFillColor(black)
    T(c,p[1],x+28,y+36,7.5,'LSB');T(c,p[2],x+28,y+29,6.5);T(c,p[3],x+28,y+23.5,5.5)
    line(c,x,y+22,x+142,y+22,0.6);line(c,x+62,y,x+62,y+22,0.6);line(c,x+92,y,x+92,y+22,0.6)
    T(c,'Quantity',x+3,y+15,5.5);T(c,'Quantité',x+3,y+9,5.5);T(c,'Cantidad',x+3,y+3,5.5)
    T(c,p[4],x+77,y+7,9,'LSB','center')
    T(c,'Missing',x+96,y+15,5.5,'LSI');T(c,'Manquant',x+96,y+9,5.5,'LSI');T(c,'Ausente',x+96,y+3,5.5,'LSI')
for idx,p in enumerate(parts[4:]):
    x=38+idx*148
    c.drawImage(clean_crop(1,p[5],0),x+94,52,width=44,height=13,mask='auto',preserveAspectRatio=True,anchor='c')
# right column parts
right=[('','Hex Wrench','Clé Hexagonable','Llave Hexagonal','1',(0.905,0.54,0.94,0.57)),
('E','Bolt','Boulon','Tornillo','8',(0.87,0.65,0.96,0.685)),
('F','Metal Washer','Rondelle en métal','Arandela de metal','8',(0.905,0.74,0.94,0.77)),
('K','Wood Dowel','Goujon en bois','Clavija de madera','1',(0.868,0.842,0.905,0.872))]
for idx,p in enumerate(right):
    x=632;y=150-idx*42
    rect(c,x,y,122,40,0.8)
    if p[0]:
        rect(c,x,y+20,20,20,0.8,black);c.setFillColor(white);c.setFont('LSB',11);c.drawCentredString(x+10,y+26,p[0]);c.setFillColor(black);tx=x+23
    else:tx=x+4
    T(c,p[1],tx,y+32,7,'LSB');T(c,p[2],tx,y+26,6);T(c,p[3],tx,y+20.5,5.5)
    c.drawImage(clean_crop(1,p[5],0),x+72,y+21,width=46,height=17,mask='auto',preserveAspectRatio=True,anchor='c')
    line(c,x,y+20,x+122,y+20,0.6);line(c,x+48,y,x+48,y+20,0.6);line(c,x+74,y,x+74,y+20,0.6)
    T(c,'Quantity',x+3,y+13,5);T(c,'Quantité',x+3,y+8,5);T(c,'Cantidad',x+3,y+3,5)
    T(c,p[4],x+61,y+6,8,'LSB','center')
    T(c,'Missing',x+78,y+13,5,'LSI');T(c,'Manquant',x+78,y+8,5,'LSI');T(c,'Ausente',x+78,y+3,5,'LSI')
footer(c);c.showPage()

# ---------- PAGE 2 ----------
header2(c,2)
c.drawImage(clean_crop(2,(0.055,0.105,0.965,0.925),0.35),38,28,width=716,height=424,mask='auto')
footer(c);c.showPage()

# ---------- PAGE 3 ----------
header2(c,3)
c.drawImage(clean_crop(3,(0.045,0.09,0.965,0.752),0.3),38,142,width=716,height=310,mask='auto')
# tip (mask is inherent: crop stops above care box; tip text in crop replaced)
c.setFillColor(white);c.rect(38,142,330,42,stroke=0,fill=1);c.setFillColor(black)
c.setFillColor(white);c.rect(38,180,90,10,stroke=0,fill=1);c.rect(560,140,194,8,stroke=0,fill=1);c.setFillColor(black)
T(c,'Tip:  Recommend to have helping hands for this step.',72,172,7.5,'LSB')
T(c,"Conseil : demandez de l'aide pour cette étape.",72,162,7.5,'LSB')
T(c,'Consejo: Se recomienda que le ayuden para este paso.',72,152,7.5,'LSB')
c.setFillColor(white);c.rect(330,132,424,16,stroke=0,fill=1);c.setFillColor(black)
rect(c,38,28,716,104,1);line(c,277,28,277,132,0.7);line(c,516,28,516,132,0.7)
care=[('Care instructions:','Proper care and treatment are essential to preserve the natural beauty of this wood product. To clean wood surfaces, wipe with wet cloth and dry thoroughly. Use mild soap if necessary. Occasional mineral oil treatment will revitalize wood. Use good furniture oil and follow manufacturer’s instruction for application. Avoid use of commercial waxes or polishes, glass cleaners or abrasive cleaning materials.'),
("Instructions d'entretien:",'Il est très important de bien entretenir et de bien traiter ce produit en bois pour en préserver la beauté naturelle. Pour nettoyer les surfaces en bois, essuyez avec un linge humide et séchez à fond. Utilisez un savon doux au besoin. Un traitement occasionnel avec de l’huile minérale revitalisera le bois. Utilisez une bonne huile à meuble et suivez les instructions du fabricant pour l’application. Évitez d’utiliser des cires ou des produits à polir de type commercial, des produits pour vitres ou des matériaux de nettoyage abrasifs.'),
('Instrucciones para el cuidado:','Cuidado y trato apropiado son esenciales para preservar la belleza natural de este producto de madera. Para limpiar las superficies de madera, frótelo con algo húmedo y séquelo bien. Use un jabón suave si es necesario. Un tratamiento ocasional con aceite mineral revitalizará la madera. Use un buen aceite para muebles y siga las instrucciones del fabricante para aplicarlo. Evite el uso de ceras o pulidores comerciales, limpiadores de cristales o materiales abrasivos.')]
for i,(h,b) in enumerate(care):
    x=46+i*239;T(c,h,x,120,7.5,'LSB');wrap(c,b,x,110,224,7,'LS',8.3)
footer(c);c.showPage();c.save()
print(OUT,os.path.getsize(OUT))
