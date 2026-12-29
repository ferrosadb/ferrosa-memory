// Single stream BF16 inference. FP32 storage for cuBLAS, accumulation and
// softmax. All projections are rounded before the next model operation.
#define K extern "C" __global__
#define L threadIdx.x
#define I (blockIdx.x * blockDim.x + L)
__device__ float bf(float x) {
    unsigned bits=__float_as_uint(x);
    return __uint_as_float((bits+0x7fff+((bits>>16)&1))&0xffff0000u);
}
__device__ float sum(float x) {
    for(int d=16;d;d/=2)x+=__shfl_xor_sync(0xffffffffu,x,d);
    return x;
}
K void gather(const float* table,const unsigned* ids,float* out,int width) {
    out[I]=table[ids[I/width]*width+I%width];
}
K void qr_norm(const float* x,const float* w,float* y,int width) {
    int base=blockIdx.x*width;
    float s=0;
    for(int i=L;i<width;i+=32)s+=x[base+i]*x[base+i];
    float inv=rsqrtf(sum(s)/width+1e-6f);
    for(int i=L;i<width;i+=32)y[base+i]=bf(x[base+i]*inv*w[i]);
}
K void rotary(const float* x,const float* w,float* y,int heads,int time,float theta_base) {
    int base=blockIdx.x*128;
    int pos=(blockIdx.x/heads)%time;
    float vec[4],s=0;
    for(int i=0;i<4;i++){
        vec[i]=bf(x[base+L+32*i]);
        s+=vec[i]*vec[i];
    }
    float inv=rsqrtf(sum(s)/128+1e-6f);
    for(int i=0;i<4;i++)vec[i]=bf(vec[i]*inv*w[L+32*i]);
    for(int i=0;i<2;i++){
        int j=L+32*i;
        float theta=pos*powf(theta_base,-j/64.f);
        float c=cosf(theta),d=sinf(theta);
        y[base+j]=bf(vec[i]*c-vec[i+2]*d);
        y[base+j+64]=bf(vec[i]*d+vec[i+2]*c);
    }
}
// One warp owns one attention head and token, online softmax never
// stores a sequence-length squared tensor.
K void attend(const float* q,const float* k,const float* v,float* y,int time,int heads) {
    int row=blockIdx.x/heads, head=blockIdx.x%heads, base=blockIdx.x*128;
    float acc[4]={},den=0,peak=-1.e30f;
    for(int j=row-row%time;j<=row;j++){
        int offset=j*1024+(head/(heads/8))*128;
        float s=0;
        for(int i=L;i<128;i+=32)s+=q[base+i]*k[offset+i];
        s=sum(s)*0.0883883476483f;
        float next=fmaxf(peak,s),a=expf(peak-next),b=expf(s-next);
        for(int i=0;i<4;i++)acc[i]=a*acc[i]+b*bf(v[offset+L+i*32]);
        den=den*a+b;
        peak=next;
    }
    for(int i=0;i<4;i++)y[base+L+i*32]=bf(acc[i]/den);
}
K void residual(float* x,const float* y) {x[I]=bf(x[I]+bf(y[I]));}
K void gate(float* g,const float* u) {
    float a=bf(g[I]);
    g[I]=bf(bf(a*bf(1.f/(1.f+expf(-a))))*bf(u[I]));
}

// One warp per query token. Normalize over the causal prefix before
// accumulating its attention mass, with O(context) scratch across all heads.
K void qr_capture(const float* q,const float* k,float* scores,int start,int time,int head) {
    int row=start+blockIdx.x, base=(row*32+head)*128;
    float den=0, peak=-1.e30f;
    for(int pass=0;pass<2;++pass) {
        for(int j=0;j<=row;++j) {
            int offset=j*1024+(head/4)*128;
            float s=0;
            for(int i=L;i<128;i+=32)s+=q[base+i]*k[offset+i];
            s=sum(s)*0.0883883476483f;
            if(pass==0) {
                float next=fmaxf(peak,s);
                den=den*expf(peak-next)+expf(s-next);
                peak=next;
            } else if(L==0) {
                atomicAdd(scores+j,expf(s-peak)/(den*(time-start)));
            }
        }
    }
}
