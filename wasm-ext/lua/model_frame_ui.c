// Companion client module for OreoFrame. This event handler may be combined
// with other UI code by calling start/events/render from the existing exports.
typedef long long Ref;
#define IMPORT(n) __attribute__((import_module("vera:client@1.0"),import_name("client_" #n)))
#define EXPORT(n) __attribute__((export_name("client_" #n)))
IMPORT(node_create) int create(int,Ref,const void*,int,Ref*);
IMPORT(node_remove) int drop(Ref);
IMPORT(set) int set(Ref,int,Ref);
IMPORT(frame) int frame(void);
IMPORT(lookup) int lookup(int,const char*,int,int*);
IMPORT(log) void report(const char*,int);
typedef struct {int prop,reserved;Ref value;} Prop;
typedef struct {int kind,source;Ref object;int id,value;const Ref *data;int len;} Event;
typedef struct {Ref node,object;int start,duration,x,y,tx,ty,phase,speed,last,token,dx,dy,a,tx2,ty2,ta,angle,end_angle;} Slot;
static Slot slots[256];
static int hide,shift_x,shift_y,opacity,layers,capture,extended,rotation,v3_ready;
static unsigned overflow;
static int anchor,live,sx,sy,wave,period,phase,ready;
#define FIND(p,name) if(lookup(19,name,sizeof(name)-1,&p)) return
EXPORT(on_start) void start(void) {
    FIND(anchor,"Anchor"); FIND(live,"AnchorFrame");
    FIND(sx,"FrameScaleX"); FIND(sy,"FrameScaleY");
    FIND(wave,"FrameWave"); FIND(period,"FramePeriod"); FIND(phase,"FramePhase");
    ready=1;
    FIND(hide,"HideAnchor"); FIND(shift_x,"FrameOffsetX"); FIND(shift_y,"FrameOffsetY");
    FIND(opacity,"FrameAlpha"); FIND(layers,"FrameLayers");
    FIND(capture,"FrameCapture");
    extended=1;
    FIND(rotation,"FrameAngle");
    v3_ready=1;
}
static int lerp(int a,int b,int t,int duration) {
    return duration>1 ? a+(b-a)*t/(duration-1) : a;
}
static void update(Slot *s,int now) {
    int t=now-s->start;
    if(t>=s->duration) {
        drop(s->node);
        s->node=0;
        return;
    }
    if(t<=s->last) return;
    s->last=t;
    if(s->x!=s->tx) set(s->node,sx,lerp(s->x,s->tx,t,s->duration));
    if(s->y!=s->ty) set(s->node,sy,lerp(s->y,s->ty,t,s->duration));
    if(s->dx!=s->tx2) set(s->node,shift_x,lerp(s->dx,s->tx2,t,s->duration));
    if(s->dy!=s->ty2) set(s->node,shift_y,lerp(s->dy,s->ty2,t,s->duration));
    if(s->a!=s->ta) set(s->node,opacity,lerp(s->a,s->ta,t,s->duration));
    if(s->angle!=s->end_angle) set(s->node,rotation,lerp(s->angle,s->end_angle,t,s->duration));
    if(s->speed) set(s->node,phase,(s->phase+s->speed*t)%360);
}
EXPORT(on_events) void events(const Event *e,int n) {
    int now=frame();
    for(;ready && n>0;--n,++e) {
        if(e->kind!=6 || e->source || e->id!=205481457 || e->len<88 || e->len>256 || e->len%8) continue;
        const Ref *d=e->data;
        if(d[0]<0 || d[0]>now || d[1]<-7696 || d[1]>3600) continue;
        if(d[1]==0 && e->len==88 && d[10]>0) {
            for(int j=0;j<256;j++) if(slots[j].node && slots[j].token==d[10]) {
                drop(slots[j].node);
                slots[j].node=0;
            }
            continue;
        }
        int v2=d[1]<0, duration=v2?-d[1]:d[1];
        int v3=duration>4096;
        if(v3) duration-=4096;
        if(duration>3600 || now-d[0]>=duration) continue;
        if(v3 && (!v3_ready || e->len<176 || d[19]<-36000 || d[19]>36000 ||
                  d[20]<-36000 || d[20]>36000)) continue;
        if(v2 && (!extended || e->len<160 || d[10]<=0 || d[10]>2147483647 ||
            d[11]<1 || d[11]>4194303 || d[14]<0 || d[14]>100 || d[17]<0 || d[17]>100 ||
            d[12]<-2048 || d[12]>2048 || d[13]<-2048 || d[13]>2048 ||
            d[15]<-2048 || d[15]>2048 || d[16]<-2048 || d[16]>2048)) continue;
        int token=v2?d[10]:0;
        if(d[2]<1||d[2]>400||d[3]<1||d[3]>400||d[4]<1||d[4]>400||d[5]<1||d[5]>400)continue;
        for(int i=v3?21:v2?19:10;i<e->len/8;i++) {
            Slot *s=0;
            for(int j=0;j<256;j++) {
                if(slots[j].node && now-slots[j].start>=slots[j].duration) update(slots+j,now);
                if(!slots[j].node) { if(!s)s=slots+j; }
                else if(slots[j].object==d[i] && slots[j].token==token) { s=slots+j; break; }
            }
            // At capacity a later entry can still replace an existing target.
            if(!s) {
                overflow++;
                if((overflow & (overflow-1))==0) report("OreoFrame full",14);
                continue;
            }
            if(s->node) {drop(s->node);s->node=0;}
            Prop p[]={{anchor,0,d[i]},{live,0,!(v2 && d[18]==1)},{sx,0,d[2]},{sy,0,d[3]},
                      {wave,0,d[6]},{period,0,d[7]},{phase,0,d[8]},
                      {hide,0,v2 && d[18]==1}, {layers,0,v2?d[11]:0},
                      {shift_x,0,v2?d[12]:0}, {shift_y,0,v2?d[13]:0}, {opacity,0,v2?d[14]:100},
                      {capture,0,v2 && d[18]==2?token:0},
                      {rotation,0,v3?d[19]:0}};
            Ref node=0;
            if(create(8,0,p,v3?sizeof(p):(v2?13:7)*sizeof(Prop),&node)) {report("OreoFrame failed",16);continue;}
            *s=(Slot){node,d[i],d[0],duration,d[2],d[3],d[4],d[5],d[8]%360,d[9]%361,-1,token};
            if(v3) {s->angle=d[19];s->end_angle=d[20];}
            if(v2) {
                s->dx=d[12];s->dy=d[13];s->a=d[14];
                s->tx2=d[15];s->ty2=d[16];s->ta=d[17];
            }
            update(s,now);
#ifdef TEST
            report("OreoFrame active",16);
#endif
        }
    }
}
EXPORT(on_render) void render(float dt,float alpha) {
    int now=frame();
    for(int i=0;i<256;i++)if(slots[i].node) update(slots+i,now);
}
