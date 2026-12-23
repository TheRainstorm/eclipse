in vec2 uv;
out vec4 output_color;
uniform sampler2D plane0;
uniform sampler2D plane1;
uniform sampler2D plane2;
uniform int pixel_layout;
uniform bool hdr_input;
uniform bool hdr_output;
uniform float sdr_white;
uniform float source_white;
float gamma_channel(float v){float a=abs(v);return sign(v)*(a<=0.0031308?a*12.92:1.055*pow(a,1.0/2.4)-0.055);}
vec3 hdr_color(vec3 rgb){
    if(hdr_output) rgb/=sdr_white;
    else {
        rgb=max(rgb*80.0/source_white,vec3(0));float peak=max(rgb.r,max(rgb.g,rgb.b));
        if(peak>0.75) rgb=(rgb/peak)*(1.0-0.25*exp(-4.0*(peak-0.75)));
    }
    return vec3(gamma_channel(rgb.r),gamma_channel(rgb.g),gamma_channel(rgb.b));
}
uniform vec4 coeff;
uniform vec4 levels;
uniform vec4 video_uv_layout;
uniform vec2 video_uv_origin;
uniform int enhance_sr_mode;
uniform float enhance_sharpness;
uniform int enhance_auto_hdr;
uniform float enhance_peak_nits;
uniform float enhance_saturation;
uniform sampler2D cursor_alpha;
uniform sampler2D cursor_xor;
uniform bool cursor_enabled;
uniform vec4 cursor_bounds;

float srgb_to_linear_ch(float c) {
    float a = clamp(c, 0.0, 1.0);
    return a <= 0.04045 ? a / 12.92 : pow((a + 0.055) / 1.055, 2.4);
}
vec3 srgb_to_linear_vec(vec3 c) {
    return vec3(srgb_to_linear_ch(c.r), srgb_to_linear_ch(c.g), srgb_to_linear_ch(c.b));
}
vec3 auto_hdr_itm_gl(vec3 srgb) {
    vec3 lin = srgb_to_linear_vec(srgb);
    float sw = clamp(source_white, 80.0, 500.0);
    float peak = max(clamp(enhance_peak_nits, 250.0, 2000.0), sw * 1.25);
    float ratio = peak / sw;
    float lum = dot(lin, vec3(0.2126, 0.7152, 0.0722));
    float gain = 1.0;
    if (lum > 0.25) {
        float x = clamp((lum - 0.25) / 0.75, 0.0, 1.0);
        float knee = x * x * (3.0 - 2.0 * x);
        float highlight_nits = sw * (1.0 + (ratio - 1.0) * pow(knee, 1.35));
        gain = highlight_nits / sw;
    }
    vec3 out_lin = lin * (sw / 80.0) * gain;
    float sat = clamp(enhance_saturation, 0.8, 1.4);
    float out_lum = dot(out_lin, vec3(0.2126, 0.7152, 0.0722));
    out_lin = max(vec3(out_lum) + (out_lin - vec3(out_lum)) * sat, vec3(0.0));
    return out_lin;
}
vec3 sample_video_rgb(int layout_kind, bool is_hdr, vec2 raw_uv) {
    vec2 video_uv=raw_uv*video_uv_layout.xy;
    vec2 luma_uv=video_uv_origin+clamp(video_uv,video_uv_layout.zw*0.5,video_uv_layout.xy-video_uv_layout.zw*0.5);
    vec2 chroma_uv=video_uv_origin+clamp(video_uv+vec2(layout_kind==5?video_uv_layout.z*0.5:0.0,0.0),video_uv_layout.zw,video_uv_layout.xy-video_uv_layout.zw);
    if(layout_kind==3 || layout_kind==4) {return texture(plane0,luma_uv).rgb;}
    if(layout_kind==2) {return texture(plane0,luma_uv).bgr;}
    float factor=layout_kind==5 ? 65535.0/(64.0*1023.0) : 1.0;
    float y=(texture(plane0,luma_uv).r*factor-levels.x)*levels.y;
    vec2 chroma=(layout_kind==0 || layout_kind==5) ? texture(plane1,chroma_uv).rg : vec2(texture(plane1,chroma_uv).r,texture(plane2,chroma_uv).r);
    chroma=(chroma*factor-vec2(levels.z))*levels.w;
    vec3 rgb=vec3(y+coeff.x*chroma.y,y-coeff.y*chroma.x-coeff.z*chroma.y,y+coeff.w*chroma.x);
    if(is_hdr) {
        vec3 p=pow(clamp(rgb,0.0,1.0),vec3(32.0/2523.0));
        vec3 wide=10000.0/80.0*pow(max(p-3424.0/4096.0,vec3(0.0))/(2413.0/128.0-(2392.0/128.0)*p),vec3(16384.0/2610.0));
        return vec3(dot(wide,vec3(1.660491,-0.587641,-0.072850)),dot(wide,vec3(-0.124550,1.132900,-0.008349)),dot(wide,vec3(-0.018151,-0.100579,1.118730)));
    }
    return clamp(rgb,0.0,1.0);
}
void video_main(int layout_kind, bool is_hdr) {
    vec3 rgb=sample_video_rgb(layout_kind,is_hdr,uv);
    if(enhance_sr_mode > 0) {
        vec2 step_uv = video_uv_layout.zw / max(video_uv_layout.xy, vec2(1e-5));
        vec3 n = sample_video_rgb(layout_kind, is_hdr, uv + vec2(0.0, -step_uv.y));
        vec3 s = sample_video_rgb(layout_kind, is_hdr, uv + vec2(0.0,  step_uv.y));
        vec3 w = sample_video_rgb(layout_kind, is_hdr, uv + vec2(-step_uv.x, 0.0));
        vec3 e = sample_video_rgb(layout_kind, is_hdr, uv + vec2( step_uv.x, 0.0));
        vec3 mn = min(rgb, min(min(n, s), min(w, e)));
        vec3 mx = max(rgb, max(max(n, s), max(w, e)));
        float amp = clamp(enhance_sharpness, 0.0, 1.0) * (enhance_sr_mode == 2 ? 0.22 : 0.18);
        vec3 sharp = (rgb + (rgb * 4.0 - (n + s + w + e)) * amp);
        rgb = clamp(sharp, mn, mx);
    }
    if(is_hdr) {
        output_color=vec4(hdr_color(rgb),1.0);
    } else if(enhance_auto_hdr > 0 && hdr_output) {
        output_color=vec4(hdr_color(auto_hdr_itm_gl(rgb)),1.0);
    } else {
        output_color=vec4(clamp(rgb,0.0,1.0),1.0);
    }
}
void main() {
    // Give the compiler a constant NV12/SDR path while sharing the color and cursor math.
    if (pixel_layout == 0 && !hdr_input) video_main(0, false);
    else video_main(pixel_layout, hdr_input);
    if(cursor_enabled) {
        vec2 p=(uv-cursor_bounds.xy)/cursor_bounds.zw;
        if(all(greaterThanEqual(p,vec2(0))) && all(lessThan(p,vec2(1)))) {
            vec4 cursor=texture(cursor_alpha,p);
            vec3 rgb=mix(output_color.rgb,cursor.rgb,cursor.a);
            ivec3 operand=ivec3(round(texture(cursor_xor,p).rgb*255.0));
            if(any(notEqual(operand,ivec3(0)))) {
                rgb=vec3(ivec3(round(clamp(rgb,0.0,1.0)*255.0))^operand)/255.0;
            }
            output_color=vec4(rgb,1.0);
        }
    }
}
