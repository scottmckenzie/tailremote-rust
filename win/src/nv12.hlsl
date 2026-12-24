// BGRA to NV12: BT.709, 16-235, chroma sited left. The SDR path of TailRemote's DesktopColor.cpp.
Texture2D source : register(t0);
SamplerState linear_clamp : register(s0);
cbuffer Target : register(b0) {
    float2 size; // of the luma plane
    float2 unused;
};

// One triangle that covers the whole target.
float4 vsMain(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
}

float psY(float4 pos : SV_Position) : SV_Target {
    uint width, height;
    source.GetDimensions(width, height);
    float3 rgb;
    if (width == uint(size.x) && height == uint(size.y)) {
        rgb = source.Load(int3(int2(pos.xy), 0)).rgb;
    } else {
        rgb = source.SampleLevel(linear_clamp, pos.xy / size, 0).rgb;
    }
    return saturate((16.0 + 219.0 * dot(rgb, float3(0.2126, 0.7152, 0.0722))) / 255.0);
}

float2 psUV(float4 pos : SV_Position) : SV_Target {
    // Each sample lies on a corner of four pixels and so averages them. The two together weigh
    // three columns 1:2:1 around the left pixel of the pair, which is where the sample belongs.
    float2 corner = 2.0 * floor(pos.xy);
    float3 left = source.SampleLevel(linear_clamp, (corner + float2(0.0, 1.0)) / size, 0).rgb;
    float3 right = source.SampleLevel(linear_clamp, (corner + float2(1.0, 1.0)) / size, 0).rgb;
    float3 rgb = 0.5 * (left + right);
    float cb = (128.0 + 224.0 * dot(rgb, float3(-0.114572, -0.385428, 0.5))) / 255.0;
    float cr = (128.0 + 224.0 * dot(rgb, float3(0.5, -0.454153, -0.045847))) / 255.0;
    return saturate(float2(cb, cr));
}
