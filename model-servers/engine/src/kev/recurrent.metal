// The Gated DeltaNet recurrence. Follows mlx-lm's gated_delta kernel, so that
// scores match it: see NOTICE for its copyright and license.
//
// One SIMD group owns one value channel of a 128 x 128 state matrix. Each lane
// owns four consecutive key components, which fixes the order of reductions.
uint lane = thread_position_in_grid.x;
uint d = thread_position_in_grid.y;
uint bh = thread_position_in_grid.z;
uint row = (bh * 128 + d) * 128 + lane * 4;
float s[4];
for(uint i=0;i<4;i++) s[i]=initial[row+i];
for(uint t=0;t<steps;t++){
    uint vh = ((bh / 32) * steps + t) * 32 + bh % 32;
    uint base = (vh / 2) * 128 + lane * 4;
    float estimate=0;
    for(uint i=0;i<4;i++){
        s[i] *= decay[vh];
        estimate += s[i] * k[base+i];
    }
    float change = (v[vh*128+d] - simd_sum(estimate)) * beta[vh];
    float result=0;
    for(uint i=0;i<4;i++){
        s[i] += k[base+i] * change;
        result += s[i] * q[base+i];
    }
    result=simd_sum(result);
    if(lane==0) y[vh*128+d]=static_cast<bfloat>(result);
}
for(uint i=0;i<4;i++) final_state[row+i]=s[i];
