// 32x16 pixels per group; bits are exact, not hash matches. Ignore alpha.
Texture2D<float4> image : register(t0);
Texture2D<float4> previous : register(t1);
Texture2D<float4> shadow : register(t2);
RWStructuredBuffer<uint> result : register(u0);
// result = [tile flags, 4 totals, signed dy, crop change/flat/samples, optional pack area, votes]
cbuffer Motion : register(b0) {
    uint groups; uint payload; uint capacity; uint bins;
    int2 predicted; uint videoSamples;
    uint4 crop;
};
groupshared uint mask;
groupshared uint slot;

uint pixel(Texture2D<float4> tex, uint2 p) {
    uint3 c = (uint3)(tex[p].rgb * 255.0 + 0.5);
    return c.x | (c.y<<8) | (c.z<<16);
}

[numthreads(16,16,1)]
void tiles(uint3 g:SV_GroupID, uint3 tid:SV_GroupThreadID, uint i:SV_GroupIndex) {
    uint w,h; image.GetDimensions(w,h);
    uint totalsOffset=((w+31)/32)*((h+15)/16);
    int2 shift=int2(predicted.x,asint(result[totalsOffset+4]));
    // One mismatching probe disproves equality, but a match never proves
    // HOLD. For textured video, conservatively mark ALL tiles dirty. If
    // policy still requests lossless pixels, it gets a full readback.
    bool videoChange = videoSamples && result[totalsOffset+1] && 2*result[totalsOffset]<videoSamples;
    if (!i) mask = videoChange ? 3 : 0;
    GroupMemoryBarrierWithGroupSync();
    uint bits = 0;
    bool spatial = crop.z != 0;
    [branch] if (!videoChange) {
        [unroll] for (uint dx=0; dx<32; dx+=16) {
            uint2 p = g.xy * uint2(32,16) + tid.xy + uint2(dx,0);
            if (p.x<w && p.y<h) {
                float3 rgb = image[p].rgb;
                // A nonzero motion capacity guarantees that previous and
                // shadow are the same immutable texture.
                bool changed = any(rgb != previous[p].rgb);
                bool inside = spatial && all(p >= crop.xy) && all(p < crop.zw);
                if (spatial) {
                    // Outside the crop our host scratch matches the previous
                    // capture. Inside it no CPU pixels are needed for Core.
                    if (changed) bits |= inside ? 9 : 3;
                    if (inside && !any(p % 8) && p.x+3 < crop.z) {
                        InterlockedAdd(result[totalsOffset+7],1);
                        if (all(rgb == image[p+uint2(1,0)].rgb)
                            && all(rgb == image[p+uint2(2,0)].rgb)
                            && all(rgb == image[p+uint2(3,0)].rgb))
                            InterlockedAdd(result[totalsOffset+6],1);
                    }
                } else if (changed) bits |= capacity ? 3 : 1;
                [branch] if (!capacity && !spatial) {
                    if (any(rgb != shadow[p].rgb)) bits |= 2;
                }
                if (any(shift) && !inside) {
                    int2 src = int2(p) + shift;
                    if (any(src < 0) || any(src >= int2(w,h))) bits |= 4;
                    else if (spatial && all(src >= int2(crop.xy)) && all(src < int2(crop.zw))) bits |= 4;
                    else if (any(rgb != shadow[uint2(src)].rgb)) bits |= 4;
                }
            }
        }
    }
    if (bits) InterlockedOr(mask,bits);
    GroupMemoryBarrierWithGroupSync();
    if (!i) {
        if (mask & 8) InterlockedOr(result[totalsOffset+5],1);
        uint index = capacity;
        if (payload != 0 && (mask & 2) && (!any(shift) || (mask & 4)))
            InterlockedAdd(result[payload],1,index);
        slot = index;
        result[g.y*((w+31)/32)+g.x] = (mask & 7) | (index<capacity ? ((index+1)<<3) : 0);
    }
    // Sparse edit or scroll: append only tiles requiring fresh pixels.
    // Overflow makes the host fall back to the exact region map.
    if (payload != 0) {
        GroupMemoryBarrierWithGroupSync();
        if (slot<capacity && i<128) {
            // Four RGB pixels occupy three consecutive little-endian
            // words. Replicate clipped edges; the host ignores padding.
            uint2 q = g.xy*uint2(32,16)+uint2(4*(i%8),i/8);
            uint2 last = uint2(w-1,h-1);
            uint a = pixel(image,min(q,last));
            uint b = pixel(image,min(q+uint2(1,0),last));
            uint c = pixel(image,min(q+uint2(2,0),last));
            uint d = pixel(image,min(q+uint2(3,0),last));
            uint dst = payload+1+slot*384+i*3;
            result[dst] = a | (b<<24);
            result[dst+1] = (b>>8) | (c<<16);
            result[dst+2] = (c>>16) | (d<<8);
        }
    }
}

uint4 run(Texture2D<float4> tex, uint2 p, uint w) {
    return uint4(pixel(tex,p),pixel(tex,p+uint2(1,0)),
        pixel(tex,p+uint2(min(w-1,2u),0)),pixel(tex,p+uint2(min(w-1,3u),0)));
}

// Same stratified probes as hybrid/src/policy.rs. They never authorize
// HOLD or reuse of a pixel.
// 4 routing counters and 49 candidate vertical offsets (-24..24).
groupshared uint totals[53];
[numthreads(128,1,1)]
void probes(uint3 g:SV_GroupID, uint i:SV_GroupIndex) {
    uint w,h; image.GetDimensions(w,h);
    if (i<53) totals[i]=0;
    GroupMemoryBarrierWithGroupSync();
    uint cols = w+1-min(w,4u);
    uint sx=(cols+63)/64, sy=(h+35)/36;
    uint nx=(cols+sx-1)/sx;
    uint id=g.x*128+i;
    uint y=id/nx*sy;
    if (y<h) {
        uint x=((id%nx)*sx+y*17)%cols;
        uint4 sampleRun=run(image,uint2(x,y),w);
        if (all(sampleRun == sampleRun.x)) InterlockedAdd(totals[0],1);
        bool changed=any(sampleRun != run(previous,uint2(x,y),w));
        if (capacity ? !changed : all(sampleRun == run(shadow,uint2(x,y),w))) InterlockedAdd(totals[3],1);
        if (changed) {
            InterlockedAdd(totals[1],1);
            bool novel=true;
            [loop] for (uint r=max(24u,y)-24; r<=min(y+24,h-1); ++r) {
                if (all(sampleRun == run(previous,uint2(x,r),w))) {
                    if (any(sampleRun != sampleRun.x)) InterlockedAdd(totals[4+r+24-y],1);
                    novel=false;
                    break;
                }
            }
            if (novel) InterlockedAdd(totals[2],1);
        }
    }
    GroupMemoryBarrierWithGroupSync();
    if (i<53) result[bins+g.x*53+i]=totals[i];
}

// One group reduces this frame's votes before tile verification. There is
// no host round trip between the three ordered compute dispatches.
groupshared uint winner;
[numthreads(64,1,1)]
void reduce(uint i:SV_GroupIndex) {
    uint w,h; image.GetDimensions(w,h);
    uint offset=((w+31)/32)*((h+15)/16);
    if (!i) winner=0;
    GroupMemoryBarrierWithGroupSync();
    if (i<53) {
        uint n=0;
        [loop] for (uint g=0;g<groups;++g) n+=result[bins+g*53+i];
        if (i<4) result[offset+i]=n;
        else if (n>=16) InterlockedMax(winner,(n<<6)|(i-4));
    }
    GroupMemoryBarrierWithGroupSync();
    if (!i) {
        int dy=(winner && capacity) ? (int)(winner&63)-24 : 0;
        result[offset+4]=asuint(predicted.x ? predicted.y : dy);
        result[offset+5]=0;
        result[offset+6]=0;
        result[offset+7]=0;
        if (payload) result[payload]=0;
    }
}
