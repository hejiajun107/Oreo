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
typedef struct {Ref node,object;int start,duration,x,y,tx,ty,phase,speed,last;} Slot;
static Slot slots[256];
static int anchor,live,sx,sy,wave,period,phase,ready;
#define FIND(p,name) if(lookup(19,name,sizeof(name)-1,&p)) return
EXPORT(on_start) void start(void) {
    FIND(anchor,"Anchor"); FIND(live,"AnchorFrame");
    FIND(sx,"FrameScaleX"); FIND(sy,"FrameScaleY");
    FIND(wave,"FrameWave"); FIND(period,"FramePeriod"); FIND(phase,"FramePhase");
    ready=1;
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
    if(s->speed) set(s->node,phase,(s->phase+s->speed*t)%360);
}
EXPORT(on_events) void events(const Event *e,int n) {
    int now=frame();
    for(;ready && n>0;--n,++e) {
        if(e->kind!=6 || e->source || e->id!=205481457 || e->len<88 || e->len>256 || e->len%8) continue;
        const Ref *d=e->data;
        if(d[0]<0 || d[0]>now || d[1]<1 || d[1]>3600 || now-d[0]>=d[1]) continue;
        if(d[2]<1||d[2]>400||d[3]<1||d[3]>400||d[4]<1||d[4]>400||d[5]<1||d[5]>400)continue;
        for(int i=10;i<e->len/8;i++) {
            Slot *s=0;
            for(int j=0;j<256;j++) {
                if(!slots[j].node) { if(!s)s=slots+j; }
                else if(slots[j].object==d[i]) { s=slots+j; break; }
            }
            // At capacity a later entry can still replace an existing target.
            if(!s) continue;
            if(s->node) {drop(s->node);s->node=0;}
            Prop p[]={{anchor,0,d[i]},{live,0,1},{sx,0,d[2]},{sy,0,d[3]},
                      {wave,0,d[6]},{period,0,d[7]},{phase,0,d[8]}};
            Ref node=0;
            if(create(8,0,p,sizeof(p),&node)) {report("OreoFrame failed",16);continue;}
            *s=(Slot){node,d[i],d[0],d[1],d[2],d[3],d[4],d[5],d[8]%360,d[9]%361,-1};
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
