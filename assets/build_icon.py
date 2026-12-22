from PIL import Image, ImageDraw, ImageFilter
from pathlib import Path
import math
a=Path(__file__).parent
n=1024
k=n/256
def box(b):return tuple(round(x*k) for x in b)
def points(p):return [tuple(round(x*k) for x in q) for q in p]
def blend(u,v,t):return tuple(round(a+(b-a)*t) for a,b in zip(u,v))
base=Image.new("RGBA",(n,n))
mask=Image.new("L",base.size);ImageDraw.Draw(mask).rounded_rectangle(box((13,13,243,243)),radius=round(53*k),fill=255)
for y in range(n):
    v=y/k; t=max(0,min(1,(v-13)/230))
    for x in range(n):
        xx=x/k
        base.putpixel((x,y),(*blend((33,44,55),(9,14,21),t),255))
base.putalpha(mask)
d=ImageDraw.Draw(base)
d.rounded_rectangle(box((14,14,242,242)),radius=round(52*k),outline=(110,142,159,255),width=round(3*k))
d.rounded_rectangle(box((21,21,235,235)),radius=round(47*k),outline=(40,53,64,255),width=round(2*k))
d.line(points([(72,22),(182,22)]),fill=(160,185,194,255),width=round(2*k))
# Broken replay ring; its open side frames the bold playhead.
d.arc(box((56,56,200,200)),start=37,end=290,fill=(147,219,229,255),width=round(14*k))
d.arc(box((56,56,200,200)),start=165,end=283,fill=(202,246,247,255),width=round(14*k))
for angle,color in [(37,(147,219,229,255)),(290,(202,246,247,255))]:
    q=math.radians(angle);x=128+65.5*math.cos(q);y=128+65.5*math.sin(q)
    d.ellipse(box((x-6.9,y-6.9,x+6.9,y+6.9)),fill=color)
# The low-detail shape stays sharp in a 16px taskbar.
def rounded_poly(poly,color,r):
    dp=ImageDraw.Draw(base)
    dp.polygon(points(poly),fill=color)
    dp.line(points(poly+[poly[0]]),fill=color,width=round(2*r*k),joint='curve')
    for x,y in poly:dp.ellipse(box((x-r,y-r,x+r,y+r)),fill=color)
rounded_poly([(113,91),(172,128),(113,165)],(12,21,30,255),7)
rounded_poly([(111,94),(166,128),(111,162)],(212,250,247,255),5)
d=ImageDraw.Draw(base)
d.line(points([(115,105),(115,147)]),fill=(235,255,253,255),width=round(2*k))
sizes=[(16,16),(20,20),(24,24),(32,32),(40,40),(48,48),(64,64),(96,96),(128,128),(256,256)]
art=base.resize((256,256),Image.Resampling.LANCZOS)
art.save(a/"rimfall_clip.png")
art.save(a/"rimfall_clip.ico",sizes=sizes)
(a/"tray.rgba").write_bytes(base.resize((32,32),Image.Resampling.LANCZOS).tobytes())
preview=Image.new("RGB",(590,284),(15,18,24))
for s,x in [(256,14),(96,304),(48,420),(32,492),(16,547)]:
    icon=base.resize((s,s),Image.Resampling.LANCZOS)
    preview.paste(icon,(x,(284-s)//2),icon)
preview.save(a/"icon-preview.png")

