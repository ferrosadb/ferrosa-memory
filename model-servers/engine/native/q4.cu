// Header-free Ampere kernels. Activations use float storage with explicit
// BF16 rounding at the model's operation boundaries. State stays in FP32.
#define KERNEL extern "C" __attribute__((global))
#define DEV __attribute__((device)) inline
#define TX __nvvm_read_ptx_sreg_tid_x()
#define BX __nvvm_read_ptx_sreg_ctaid_x()
#define BY __nvvm_read_ptx_sreg_ctaid_y()
#define WARP (BX*8+TX/32)
#define IDX (BX*256+TX)
using U=unsigned;
using H=unsigned short;
using Byte=unsigned char;
DEV float f(H x){return __builtin_bit_cast(float,U(x)<<16);}
DEV float bf(float x){
    H y;asm("cvt.rn.bf16.f32 %0,%1;":"=h"(y):"f"(x));return f(y);
}
DEV U pair(float x,float y){
    U z;asm("cvt.rn.bf16x2.f32 %0,%1,%2;":"=r"(z):"f"(y),"f"(x));return z;
}
DEV float ex(float x){
    float z;asm("ex2.approx.f32 %0,%1;":"=f"(z):"f"(x*1.44269504089f));return z;
}
DEV float sig(float x){return 1.f/(1.f+ex(-x));}
// Keep the BF16 intermediate rounding of MLX's symmetric sigmoid.
DEV float sigmoid_bf(float x){
    float tail=bf(1.f/bf(1.f+bf(ex(__builtin_fabsf(x)))));
    return x<0?tail:bf(1.f-tail);
}
DEV float sum(float x){
    for(int i=16;i;i>>=1){
        float y;
        asm("shfl.sync.bfly.b32 %0,%1,%2,31,0xffffffff;":"=f"(y):"f"(x),"r"(i));
        x+=y;
    }
    return x;
}
DEV float inv(float x){
    float y;asm("sqrt.rn.f32 %0,%1;":"=f"(y):"f"(x));return 1.f/y;
}
// One warp computes 32 output channels by 32 tokens. Each lane supplies
// two adjacent BF16 values per fragment. Both projection dimensions are
// divisible by 32; only the token dimension needs predication.
KERNEL void q4(const float* x,const Byte* w,const H* s,const H* b,
               float* out,int d,int m,int n){
    int lane=TX%32, r=BX*32+lane/4, t=BY*32+lane/4, k=lane%4*2;
    float c[2][4][4]={};
    int split=__nvvm_read_ptx_sreg_ctaid_z();
    int width=d/__nvvm_read_ptx_sreg_nctaid_z();
    out+=split*m*n;
    for(int j=split*width;j<(split+1)*width;j+=16){
        U a[2][4],v[4][2];
        #pragma unroll
        for(int i=0;i<4;i++){
            int off=(r+i*8)*d+j+k;
            float sc=f(s[off/64]),bias=f(b[off/64]);
            #pragma unroll
            for(int h=0;h<2;h++){
                Byte q=w[off/2+h*4];
                a[i/2][i%2+h*2]=pair((q&15)*sc+bias,(q>>4)*sc+bias);
                int id=t+i*8,ix=id*d+j+k+h*8;
                v[i][h]=id<n?pair(x[ix],x[ix+1]):0;
            }
        }
        #pragma unroll
        for(int i=0;i<2;i++){
            #pragma unroll
            for(int z=0;z<4;z++){
                float *p=c[i][z];
                asm("mma.sync.aligned.m16n8k16.row.col.f32.bf16.bf16.f32 "
                    "{%0,%1,%2,%3},{%4,%5,%6,%7},{%8,%9},{%0,%1,%2,%3};"
                    :"+f"(p[0]),"+f"(p[1]),"+f"(p[2]),"+f"(p[3])
                    :"r"(a[i][0]),"r"(a[i][1]),"r"(a[i][2]),"r"(a[i][3]),"r"(v[z][0]),"r"(v[z][1]));
            }
        }
    }
    #pragma unroll
    for(int i=0;i<2;i++){
        #pragma unroll
        for(int z=0;z<4;z++){
            #pragma unroll
            for(int h=0;h<4;h++){
                int token=BY*32+8*z+k+h%2;
                if(token<n)out[token*m+r+i*16+(h/2)*8]=bf(c[i][z][h]);
            }
        }
    }
}
KERNEL void embed(const U* ids,const Byte* w,const H* s,const H* b,float* y){
    int i=IDX,off=ids[i/4096]*4096+i%4096;
    y[i]=bf(((w[off/2]>>(4*(off%2)))&15)*f(s[off/64])+f(b[off/64]));
}
KERNEL void residual(float* h,const float* y){int i=IDX;h[i]=bf(h[i]+y[i]);}
KERNEL void swiglu(float* x,const float* up){
    int i=IDX;x[i]=bf(bf(x[i]*sigmoid_bf(x[i]))*up[i]);
}
DEV float weighted_norm(float value,float weight,int compat){
    return bf((compat?bf(value):value)*weight);
}
KERNEL void norm(const float* x,const float* w,float* y,int compat){
    int i=BX*4096+TX;
    __attribute__((shared)) float part[8];
    float v=0;
    for(int j=0;j<4096;j+=256)v+=x[i+j]*x[i+j];
    v=sum(v);
    if(TX%32==0)part[TX/32]=v;
    asm volatile("bar.sync 0;":::"memory");
    float scale=inv(sum(TX%32<8?part[TX%32]:0.f)/4096+1e-6f);
    for(int j=0;j<4096;j+=256)y[i+j]=weighted_norm(x[i+j]*scale,w[TX+j],compat);
}
// Prefix and branch use the same convolution. Keep only the last three
// inputs of the prefix as history, including zero padding for short states.
KERNEL void conv(const float* x,const float* w,const float* history,
                 float* qkv,float* next,int len,int prefix){
    int i=IDX,ch=i%8192,t=i/8192%len;
    float v=0;
    for(int j=0;j<4;j++){
        int back=3-j;
        float z=t>=back?x[i-back*8192]:(prefix?0.f:history[(3+t-back)*8192+ch]);
        v+=z*w[ch*4+j];
    }
    if(prefix&&t+3>=len)next[(t+3-len)*8192+ch]=x[i];
    v=bf(v);v=bf(v*sigmoid_bf(v));
    if(ch<4096){
        float n=v*v;
        __attribute__((shared)) float partial[8];
        n=sum(n);
        if(TX%32==0)partial[TX/32]=n;
        asm volatile("bar.sync 0;":::"memory");
        n=sum(TX%32<4?partial[(TX/128)*4+TX%32]:0.f);
        v=bf(bf(v*inv(n/128+1e-6f))*(ch<2048?1.f/128:bf(0.08838834765f)));
    }
    qkv[i]=v;
}
KERNEL void gates(const float* a,const float* b,const float* loga,const float* bias,float* out){
    int i=BX*32+TX;
    float u=bf(a[i]+bias[i%32]),v=1.f+ex(-__builtin_fabsf(u)),l;
    asm("lg2.approx.f32 %0,%1;":"=f"(l):"f"(v));
    out[i*2]=ex(-ex(loga[i%32])*bf((u>0?u:0)+l*0.69314718f));
    out[i*2+1]=sigmoid_bf(b[i]);
}
KERNEL void delta(const float* qkv,const float* ab,const float* state,
                  float* next,float* out,int len,int prefix){
    int lane=TX%32, row=WARP, h=row/128%32;
    int ix=row%4096*128+lane*4;
    float s[4];
    for(int j=0;j<4;j++)s[j]=prefix?0.f:state[ix+j];
    for(int t=0;t<len;t++){
        int pos=row/4096*len+t;
        const float* q=qkv+pos*8192+h/2*128+lane*4;
        const float* k=q+2048;
        float val=0;
        for(int j=0;j<4;j++){s[j]*=ab[(pos*32+h)*2];val+=s[j]*k[j];}
        float update=(qkv[pos*8192+4096+row%4096]-sum(val))*ab[(pos*32+h)*2+1];
        float y=0;
        for(int j=0;j<4;j++){s[j]+=k[j]*update;y+=q[j]*s[j];}
        y=sum(y);
        if(!lane)out[pos*4096+row%4096]=bf(y);
    }
    if(prefix)for(int j=0;j<4;j++)next[ix+j]=s[j];
}
KERNEL void gated(float* y,const float* z,const float* w){
    int i=IDX;
    __attribute__((shared)) float partial[8];
    float n=sum(y[i]*y[i]);
    if(TX%32==0)partial[TX/32]=n;
    asm volatile("bar.sync 0;":::"memory");
    n=sum(TX%32<4?partial[(TX/128)*4+TX%32]:0.f);
    y[i]=bf(z[i]*sig(z[i])*(y[i]*inv(n/128+1e-6f)*w[i%128]));
}
// Each block normalizes one head. Q has an extra 256 gate channels.
KERNEL void rotate(float* x,const float* w,const float* angles,int heads,int len,int offset,int compat){
    int pos=BX/heads%len+offset, i=BX*(heads==16?512:256)+TX;
    __attribute__((shared)) float part[8];
    __attribute__((shared)) float q[64];
    float v=x[i],n=sum(v*v);
    if(TX%32==0)part[TX/32]=n;
    asm volatile("bar.sync 0;":::"memory");
    n=sum(TX%32<8?part[TX%32]:0.f);
    v=weighted_norm(v*inv(n/256+1e-6f),w[TX],compat);
    if(TX<64)q[TX]=v;
    asm volatile("bar.sync 0;":::"memory");
    if(TX<64){
        int j=pos*64+(TX%32)*2;
        v=bf(v*angles[j]+(TX<32?-1.f:1.f)*q[TX^32]*angles[j+1]);
    }
    x[i]=v;
}
// Streaming causal softmax. Read the shared prefix directly. Each warp
// accumulates eight values per lane without storing a sequence-square matrix.
KERNEL void attend(const float* q,const float* k,const float* v,
                   const float* pk,const float* pv,float* out,int len,int offset){
    int head=WARP, lane=TX%32, base=(head/16/len)*len;
    int end=offset+head/16%len;
    q+=head*512+lane;
    float hi=-3.4e38f,den=0.f,acc[8]={};
    for(int t=0;t<=end;t++){
        int idx=((t<offset?t:base+t-offset)*4+head%16/4)*256+lane;
        const float* key=(t<offset?pk:k)+idx;
        const float* value=(t<offset?pv:v)+idx;
        float dot=0;
        for(int i=0;i<8;i++)dot+=q[32*i]*key[32*i];
        float score=sum(dot)/16.f;
        float next=hi>score?hi:score;
        float a=ex(hi-next),b=ex(score-next);
        den=den*a+b;
        for(int i=0;i<8;i++)acc[i]=a*acc[i]+b*value[32*i];
        hi=next;
    }
    for(int i=0;i<8;i++)
        out[head*256+lane+i*32]=bf(bf(acc[i]/den)*sigmoid_bf(q[256+i*32]));
}
KERNEL void gather(const float* x,const U* ix,float* y){
    int i=IDX;y[i]=x[ix[i/4096]*4096+i%4096];
}
// Short rows use FP32 affine products. Reuse each decoded pair for four tokens.
KERNEL void vector4(const float* x,const Byte* w,const H* s,const H* b,
                    float* y,int d,int m,int n){
    int row=WARP,lane=TX%32;
    float acc[4]={};
    for(int j=0;j<d;j+=64){
        int g=(row*d+j)/64;
        float sc=f(s[g]),bias=f(b[g]);
        Byte code=w[g*32+lane];
        float a=sc*(code&15)+bias,z=sc*(code>>4)+bias;
        #pragma unroll
        for(int i=0;i<4;i++){
            int t=BY*4+i;
            if(t<n){
                int off=t*d+j+2*lane;
                acc[i]+=x[off]*a+x[off+1]*z;
            }
        }
    }
    for(int i=0;i<4;i++){
        float v=sum(acc[i]);
        if(!lane&&BY*4+i<n)y[(BY*4+i)*m+row]=bf(v);
    }
}
KERNEL void combine(const float* partial,float* y,int count,int parts){
    int i=IDX;
    if(i>=count)return;
    float total=0;
    if(parts>=32){
        for(int j=0;j<32;j++){
            float a=partial[i+j*count];
            if(parts==64)a=bf(a+partial[i+(j+32)*count]);
            total+=a;
        }
    }else{
        for(int j=0;j<parts;j++)total=bf(total+partial[i+j*count]);
    }
    y[i]=bf(total);
}
