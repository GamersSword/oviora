// PresentBlit: pixel-shader blit of the working frame onto a flip-model
// swapchain back buffer. Flip back buffers may only transition between
// PRESENT and RENDER_TARGET (not UAV), so the present path is a fullscreen
// triangle sample instead of a compute write.

#include "HdrColor.hlsli"
#include "PresentationRotation.hlsli"
Texture2D<float4> sourceTex : register(t0);

cbuffer PresentBlitConstants : register(b0)
{
    float4 srcDims; // z flags: 1=sRGB encode, 2=fine, 4=PQ encode, 8=SDR white, 16=HDR curve, 32=PQ decode
    float4 dstDims; // x/y=client extent z/w=view center
    // Custom: static HDR brightness curve, applied on absolute nits before the PQ
    // encode. See oviora/engine/HdrOutputTuning.h for the contract; every field is
    // a no-op at its default (lift 0, mid 203, start 0, cap 0).
    float4 curve0;  // x=shadow lift EV, y=shadow range nits, z=mid-gray nits, w=highlight start nits
    float4 curve1;  // x=roll-off scale nits, y=peak cap nits (0 = off), z=ambient bars: strength 0..1 + 2 * spread in thousandths (0 = black bars), w=subtitle rows (+16: the frame is PQ)
    float4 cover[4]; // Custom: the game's subtitle rows (normalized frame x0,y0,x1,y1) filled from the picture around them
};

// Lift the shadows without touching the highlights, move the mid-gray reference
// with the peak held fixed, then roll off and cap the top end.
float HdrCurveLuminance(float nits, float4 c0, float4 c1)
{
    if (c0.x != 0.0 && c0.y > 0.0) {
        const float w = saturate(1.0 - nits / c0.y);
        nits *= 1.0 + w * w * (exp2(c0.x) - 1.0);
    }
    if (c0.z > 0.0 && abs(c0.z - 203.0) > 0.5) {
        const float peak = c1.y > 0.0 ? c1.y : 1000.0;
        if (peak > c0.z + 1.0) {
            const float g = log(c0.z / peak) / log(203.0 / peak);
            nits = peak * pow(max(nits / peak, 0.0), g);
        }
    }
    if (c0.w > 0.0 && c1.x > 0.0 && nits > c0.w) nits = c0.w + (nits - c0.w) / (1.0 + (nits - c0.w) / c1.x);
    if (c1.y > 0.0) nits = min(nits, c1.y);
    return nits;
}

float3 HdrCurve(float3 nits, float4 c0, float4 c1)
{
    // A per-channel gamma/knee changes hue and clipping negative scRGB removes
    // BT.2020 colors outside BT.709. Apply one luminance gain to all components.
    const float y = dot(nits, float3(.212639, .715169, .072192));
    if (y <= 1e-6) return nits;
    float3 mapped = nits * (HdrCurveLuminance(y, c0, c1) / y);
    if (c1.y > 0.0) {
        const float3 rgb2020 = HdrTo2020(mapped);
        const float peak = max(max(rgb2020.r, rgb2020.g), rgb2020.b);
        if (peak > c1.y) mapped *= c1.y / peak;
    }
    return mapped;
}

SamplerState linearClamp : register(s0);

struct VSOut
{
    float4 pos : SV_Position;
    float2 uv : TEXCOORD0;
};

VSOut vsMain(uint vertexId : SV_VertexID)
{
    VSOut o;
    const float2 uv = float2((vertexId << 1) & 2, vertexId & 2);
    o.pos = float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    o.uv = uv;
    return o;
}

float4 CubicWeights(float t)
{
    float t2=t*t,t3=t2*t;
    return float4(-0.5*t+t2-0.5*t3,1.0-2.5*t2+1.5*t3,
                  0.5*t+2.0*t2-1.5*t3,-0.5*t2+0.5*t3);
}

float4 FineSample(float2 uv)
{
    uint width,height;sourceTex.GetDimensions(width,height);
    float2 p=uv*float2(width,height)-0.5;
    // A cubic magnifier is not an antialiased minifier. Preserve the legacy
    // minification path instead of applying an undersized kernel to downscale.
    float footprint=max(length(ddx(p)),length(ddy(p)));
    if(footprint>1.001)return sourceTex.SampleLevel(linearClamp,uv,0);
    int2 last=int2(width,height)-1;
    if(all(abs(p-round(p))<0.0005))return sourceTex.Load(int3(clamp(int2(round(p)),int2(0,0),last),0));
    int2 base=int2(floor(p));float2 t=frac(p);
    float4 wx=CubicWeights(t.x),wy=CubicWeights(t.y);
    float4 result=0;
    [unroll]for(int y=0;y<4;++y){
        [unroll]for(int x=0;x<4;++x){
            int2 q=clamp(base+int2(x-1,y-1),int2(0,0),last);
            result+=sourceTex.Load(int3(q,0))*wx[x]*wy[y];
        }
    }
    // Bound cubic lobes to the local 2x2 neighborhood to avoid bright/dark
    // halos. Keep negative/HDR values when present in the actual neighborhood.
    float4 a=sourceTex.Load(int3(clamp(base,int2(0,0),last),0));
    float4 b=sourceTex.Load(int3(clamp(base+int2(1,0),int2(0,0),last),0));
    float4 c=sourceTex.Load(int3(clamp(base+int2(0,1),int2(0,0),last),0));
    float4 d=sourceTex.Load(int3(clamp(base+int2(1,1),int2(0,0),last),0));
    return clamp(result,min(min(a,b),min(c,d)),max(max(a,b),max(c,d)));
}

// Custom: ambient bars. A bar pixel takes the light of the picture's edge next to it. Every pixel mixes the same fixed
// points of the picture (28 along the edge x 4 rows into it, each row shifted against the others) and only the weights
// follow the pixel, smoothly: the light is a smooth function of the place on the screen, with no grain and no streaks.
// (Taps turned by an angle of their own in every pixel left a dotted texture on dark and flat pictures.)
// dist: how far outside the picture (picture heights). Near the picture the light follows its edge; further out the
// weights widen and it melts into a soft glow.
float4 AmbientSample(float2 uv,uint rotation,float dist)
{
    const float2 edge=clamp(uv,0.0,1.0);
    const float2 inward=-sign(uv-edge);
    const bool side=abs(inward.x)>0;
    const float at=side?edge.y:edge.x;
    const float grow=smoothstep(0.0,0.6,dist);
    // Widths of the two bells: along the edge at least twice the points' distance, so they never show one by one
    const float sigmaAlong=lerp(0.075,0.24,grow),sigmaIn=lerp(0.07,0.18,grow);
    float4 sum=0;float total=0;
    [loop]for(int j=0;j<4;++j){
        const float depth=0.02+j*0.085;
        const float wIn=exp(-0.5*depth*depth/(sigmaIn*sigmaIn));
        [loop]for(int i=0;i<28;++i){
            const float y=(i+0.125+0.25*((j*2)%4+(j>>1)))/28.0;
            const float d=(y-at)/sigmaAlong;
            const float w=wIn*exp(-0.5*d*d);
            const float in01=(inward.x+inward.y)>0?depth:1.0-depth;
            const float2 q=side?float2(in01,y):float2(y,in01);
            sum+=w*sourceTex.SampleLevel(linearClamp,PresentationSourceUv(q,rotation),0);
            total+=w;
        }
    }
    return sum/max(total,1e-6);
}

// Custom: translated subtitles. Only the game's letters are removed, the picture around them stays sharp: inside a
// row of the game's subtitle a pixel counts as letter when a white, nearly grey pixel is within the outline's reach
// (so the dark outline goes too), and such a pixel takes the picture next to the letters: a ring of taps around it
// that skips letter and outline taps. Where the ring finds nothing (a large bright area), the picture just above and
// below the row, blurred. uv: source frame; aspect: frame width / height; bright: a letter's least brightness in the
// encoded frame; amount: how much was filled.
float CoverLetter(float4 c,float bright)
{
    const float l=dot(c.rgb,float3(0.2126,0.7152,0.0722));
    const float spread=max(c.r,max(c.g,c.b))-min(c.r,min(c.g,c.b));
    return smoothstep(bright-0.08,bright+0.04,l)*(1.0-smoothstep(0.12,0.25,spread));
}

// One anchor of the glass at x: the picture just above and just below the row r (two heights, three points across
// each), letter pixels left out. Returns above in .above, below in .below; w = how much clean picture was found.
struct GlassAnchor{float4 above;float4 below;float wa;float wb;float4 plainA;float4 plainB;};
GlassAnchor GlassAnchorAt(float x,float4 r,float h,float aspect,float bright)
{
    GlassAnchor g;g.above=0;g.below=0;g.wa=0;g.wb=0;g.plainA=0;g.plainB=0;
    [unroll]for(int i=0;i<3;++i){
        const float px=clamp(x+(i-1)*0.25*h/aspect,0.0,1.0);
        [unroll]for(int j=0;j<2;++j){
            const float dy=(0.35+0.4*j)*h;
            const float4 a=sourceTex.SampleLevel(linearClamp,float2(px,clamp(r.y-dy,0.0,1.0)),0);
            const float4 b=sourceTex.SampleLevel(linearClamp,float2(px,clamp(r.w+dy,0.0,1.0)),0);
            const float wa=1.0-CoverLetter(a,bright),wb=1.0-CoverLetter(b,bright);
            g.above+=wa*a;g.wa+=wa;g.below+=wb*b;g.wb+=wb;
            g.plainA+=a/6.0;g.plainB+=b/6.0;
        }
    }
    return g;
}

// The glass colour at uv for row r: the two anchors around uv.x (one every 0.6 row heights, fixed to the row, so
// neighbouring pixels share them) blended across, above and below blended down the row; smooth and steady
float4 GlassColor(float2 uv,float4 r,float h,float aspect,float bright,out float found)
{
    const float stepX=0.6*h/aspect;
    const float x0=r.x-0.6*h/aspect;
    const float t=max(uv.x-x0,0.0)/stepX;
    const float k=floor(t);
    const float f=smoothstep(0.0,1.0,t-k);
    const GlassAnchor g0=GlassAnchorAt(x0+k*stepX,r,h,aspect,bright);
    const GlassAnchor g1=GlassAnchorAt(x0+(k+1.0)*stepX,r,h,aspect,bright);
    // Each anchor on its own first (letter-free average, sliding to the plain average where little clean picture
    // was found: a bright grey scene reads as "letters" everywhere), then the two anchors blended
    const float4 a0=lerp(g0.plainA,g0.above/max(g0.wa,1e-3),saturate(g0.wa/2.0));
    const float4 a1=lerp(g1.plainA,g1.above/max(g1.wa,1e-3),saturate(g1.wa/2.0));
    const float4 b0=lerp(g0.plainB,g0.below/max(g0.wb,1e-3),saturate(g0.wb/2.0));
    const float4 b1=lerp(g1.plainB,g1.below/max(g1.wb,1e-3),saturate(g1.wb/2.0));
    const float v=smoothstep(0.0,1.0,saturate((uv.y-r.y)/max(r.w-r.y,1e-4)));
    found=1.0;
    return lerp(lerp(a0,a1,f),lerp(b0,b1,f),v);
}

float4 SubtitleCover(float4 color,float2 uv,float aspect,float2 pos,float bright,out float amount)
{
    amount=0;
    const uint count=min(uint(curve1.w+0.5)&15u,4u);
    int best=-1;
    float gate=0,soft=0;
    for(uint i=0;i<count;++i){
        const float4 r=cover[i];
        const float h=max(r.w-r.y,1e-4);
        const float2 grow=float2(0.35*h/aspect,0.25*h);
        const float2 outside=max(max(r.xy-grow-uv,uv-r.zw-grow),0.0)*float2(aspect,1.0);
        const float m=1.0-smoothstep(0.0,0.1*h,length(outside));
        // The frosted glass: a little wider than the row, then fading out over 0.9 row heights (rounded, no edge)
        const float2 glass=max(max(r.xy-float2(0.4*h/aspect,0.15*h)-uv,uv-r.zw-float2(0.4*h/aspect,0.15*h)),0.0)*float2(aspect,1.0);
        const float f=1.0-smoothstep(0.0,0.9*h,length(glass));
        if(f>soft||m>gate){gate=max(gate,m);soft=max(soft,f);best=int(i);}
    }
    if(best<0||(gate<=0&&soft<=0))return color;
    const float4 r=cover[best];
    const float h=max(r.w-r.y,1e-4);
    // A letter within reach: the stroke's own pixel and rings at half and full outline reach; "near": 16 ways
    // at 1.5 and 2.2 reaches (the outline's outer edge)
    const float reach=0.10*h;
    float letter=CoverLetter(color,bright);
    [unroll]for(int k=0;k<8;++k){
        const float a=k*0.78539816+0.3926991;
        const float2 d=float2(cos(a)/aspect,sin(a))*reach;
        letter=max(letter,CoverLetter(sourceTex.SampleLevel(linearClamp,uv+d*0.5,0),bright));
        letter=max(letter,CoverLetter(sourceTex.SampleLevel(linearClamp,uv+d,0),bright));
    }
    float near=letter;
    [unroll]for(int n=0;n<16;++n){
        const float a=n*0.39269908;
        const float2 d=float2(cos(a)/aspect,sin(a))*reach;
        near=max(near,CoverLetter(sourceTex.SampleLevel(linearClamp,uv+d*1.5,0),bright));
        near=max(near,CoverLetter(sourceTex.SampleLevel(linearClamp,uv+d*2.2,0),bright));
    }
    if(gate*near<=0.05&&soft<=0)return color;
    // The frosted glass: built from fixed points along the row (smooth, steady), not per pixel
    float fw=0;
    const float4 frosted=soft>0?GlassColor(uv,r,h,aspect,bright,fw):color;
    if(gate*near<=0.05){
        // Away from the letters: only the glass
        if(fw<=0.05)return color;
        amount=0.95*soft;
        return lerp(color,float4(frosted.rgb*0.78,color.a),amount);
    }
    // The picture next to the letters: three rings of taps, each kept only where no letter is around it
    // (8 ways at 1.2 reaches); then taps darker than the kept average are left out (the outline's soft edge)
    float4 taps[36];float keep[36];
    float4 sum=0;float weight=0;
    [unroll]for(int j=0;j<36;++j){
        const float a=j*2.39996323;
        const float rr=(j<12?0.35:(j<24?0.6:0.9))*h;
        const float2 at=clamp(uv+float2(cos(a)/aspect,sin(a))*rr,0.0,1.0);
        taps[j]=sourceTex.SampleLevel(linearClamp,at,0);
        float clean=1.0-CoverLetter(taps[j],bright);
        [unroll]for(int q=0;q<8;++q){
            const float b=q*0.78539816;
            clean*=1.0-CoverLetter(sourceTex.SampleLevel(linearClamp,at+float2(cos(b)/aspect,sin(b))*reach*1.2,0),bright);
        }
        keep[j]=clean;
        sum+=clean*taps[j];weight+=clean;
    }
    const float roughL=weight>0?dot(sum.rgb/weight,float3(0.2126,0.7152,0.0722)):0;
    sum=0;weight=0;
    [unroll]for(int j2=0;j2<36;++j2){
        const float l=dot(taps[j2].rgb,float3(0.2126,0.7152,0.0722));
        const float w=keep[j2]*(1.0-smoothstep(0.015,0.06,roughL-l));
        sum+=w*taps[j2];weight+=w;
    }
    float4 fill=weight>0?sum/weight:color;
    if(weight<3.0){
        // Hardly any clean picture around (a large bright area): the row's surroundings above and below (the glass)
        float gw=0;
        const float4 around=soft>0?frosted:GlassColor(uv,r,h,aspect,bright,gw);
        fill=lerp(around,fill,saturate(weight/3.0));
    }
    // The letter itself, or a darker pixel close to one (its outline)
    const float fillL=dot(fill.rgb,float3(0.2126,0.7152,0.0722));
    const float dark=smoothstep(0.015,0.06,fillL-dot(color.rgb,float3(0.2126,0.7152,0.0722)));
    const float letters=gate*max(smoothstep(0.05,0.4,letter),dark*smoothstep(0.05,0.4,near));
    const float4 cleaned=lerp(color,fill,letters);
    // Behind the Turkish: the clean picture around, softly blurred and a little darker (frosted glass)
    const float frost=0.95*soft;
    amount=max(letters,frost);
    const float4 glass=fw>0.05?frosted:fill;
    return lerp(cleaned,float4(glass.rgb*0.78,cleaned.a),frost);
}

// Under one 8-bit step of noise: dark soft gradients without visible bands
float AmbientDither(float2 pos)
{
    return frac(52.9829189*frac(dot(pos,float2(0.06711056,0.00583715))))-0.5;
}

float4 psMain(VSOut input) : SV_Target
{
    // zoom==0 retains the original contract for diagnostic harness callers.
    float2 uv=input.uv;
    uint flags=uint(srcDims.z+0.5);
    float ambient=0,ambientDist=0;
    if(srcDims.w>0){
        float fit=min(dstDims.x/srcDims.x,dstDims.y/srcDims.y)*srcDims.w;
        uv=(input.uv-.5)*dstDims.xy/(srcDims.xy*fit)+dstDims.zw;
        if(any(uv<0)||any(uv>1)){
            if((flags&256)||curve1.z<=0)return float4(0,0,0,(flags&256)?0:1);
            // Dimmer away from the picture (distance in picture heights, so both bar kinds fade alike)
            const float2 outside=(uv-clamp(uv,0.0,1.0))*float2(srcDims.x/max(srcDims.y,1.0),1.0);
            ambientDist=length(outside);
            const float spread=floor(curve1.z*0.5)/1000.0;
            ambient=(curve1.z-2.0*floor(curve1.z*0.5))*exp(-ambientDist*3.0);
            // On its way on or off: the light reaches this far out of the picture, with a wide soft front
            if(spread<0.9995){
                const float2 bars=max(0.5*(dstDims.xy/(srcDims.xy*fit)-1.0),0.0)*float2(srcDims.x/max(srcDims.y,1.0),1.0);
                const float reach=max(length(bars),1e-3),front=reach*0.65;
                ambient*=1.0-smoothstep(0.0,1.0,(ambientDist-spread*(reach+front)+front)/front);
                if(ambient<=0)return float4(0,0,0,1);
            }
        }
    }
    float4 color;
    float covered=0;
    if(ambient>0)color=AmbientSample(uv,(flags>>6)&3,ambientDist);
    else{
        const uint rotation=(flags>>6)&3;
        uv=PresentationSourceUv(uv,rotation);
        color=(flags&2)?FineSample(uv):sourceTex.SampleLevel(linearClamp,uv,0);
        if(curve1.w>0&&!(flags&256)){
            const float aspect=(rotation&1)?srcDims.y/max(srcDims.x,1.0):srcDims.x/max(srcDims.y,1.0);
            color=SubtitleCover(color,uv,aspect,input.pos.xy,(uint(curve1.w+0.5)&16u)?0.5:0.7,covered);
        }
    }
    if((flags&256)&&color.a>1e-6)color.rgb/=color.a;
    if(flags&32)color.rgb=HdrDecodePq(color.rgb);
    if(flags&8)color.rgb*=203.0/80.0; // SDR comparison white in an HDR output.
    if(ambient>0){color.rgb*=ambient;color.a=1;}
    // Custom: static HDR curve, on absolute nits (the working space is linear
    // scRGB, 1.0 = 80 nits), before the transfer function is encoded.
    if(flags&16)color.rgb=HdrCurve(color.rgb*80.0,curve0,curve1)/80.0;
    if(flags&1){float3 c=max(color.rgb,0);color.rgb=lerp(1.055*pow(c,1.0/2.4)-0.055,c*12.92,step(c,0.0031308));}
    if(flags&4)color.rgb=HdrEncodePq(color.rgb);
    if(flags&256)color.rgb*=color.a;
    if(ambient>0||covered>0)color.rgb+=AmbientDither(input.pos.xy)/255.0;
    return color;
}
