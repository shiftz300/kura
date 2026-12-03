#include "../firmware/cyd-node/network_view.hpp"
#include <array>
#include <cassert>
#include <string>

namespace {
bool accept=true;
bool remember;
KuraAction last{};
std::string name, password;

struct AnimationCanvas {
    std::array<uint16_t,290> track{};
    unsigned paints=0, outlines=0;
    uint16_t outline_color=0;
    void fillRect(int x,int y,int w,int h,uint16_t color) {
        assert(y==123 && h==3 && x>=13 && x+w<=303);
        std::fill_n(track.begin()+(x-13),w,color);
        ++paints;
    }
    void drawRect(int x,int y,int w,int h,uint16_t color) {
        assert(x==1 && y==78 && w==30 && h==30);
        outline_color=color;
        ++outlines;
    }
};

void check_animation() {
    using Page=NetworkMenu::Page;
    AnimationCanvas canvas;
    NetworkView<AnimationCanvas> view(canvas);
    int previous=0;
    for (unsigned t=0;t<=3600;t+=30) {
        view.animate(Page::Wait,t);
        auto first=std::find(canvas.track.begin(),canvas.track.end(),0x6e12);
        int position=int(first-canvas.track.begin());
        assert(std::count(canvas.track.begin(),canvas.track.end(),0x6e12)==54);
        assert(position<=236 && std::all_of(first,first+54,[](uint16_t c){return c==0x6e12;}));
        assert(std::abs(position-previous)<=6);
        if(t==1800) assert(position==236);
        if(t==3600) assert(position==0);
        previous=position;
    }
    unsigned paints=canvas.paints;
    view.animate(Page::Wait,3601);
    assert(canvas.paints==paints);
    view.pressed_key(16,94,4000);
    view.animate(Page::Password,4000);
    assert(canvas.outlines==1 && canvas.outline_color!=0x18c3);
    auto first_color=canvas.outline_color;
    view.animate(Page::Password,4070);
    assert(canvas.outline_color<first_color && canvas.outline_color!=0x18c3);
    view.animate(Page::Password,4200);
    assert(canvas.outline_color==0x18c3);
    unsigned outlines=canvas.outlines;
    view.animate(Page::Password,4233);
    assert(canvas.outlines==outlines);
}
}
bool kura_ui_submit(KuraAction action,const char *ssid,const char *pass,bool save) {
    last=action; name=ssid?ssid:""; password=pass?pass:""; remember=save; return accept;
}
int main() {
    check_animation();
    NetworkMenu m;
    using Page=NetworkMenu::Page;
    KuraWifiState s{};
    auto touch=[&](int x,int y){return m.tap(x,y,s);};
    auto type=[&](const std::string &text) {
        for(char c:text) {
            bool found=false;
            for(int row=0; row<3 && !found; ++row) {
                const char *keys=m.row(row);
                const char *p=std::strchr(keys,c);
                if(p){ touch(16+32*(p-keys),94+32*row); found=true; }
            }
            assert(found);
        }
    };

    m.enter(s); assert(m.page==Page::Menu);
    touch(100,82);assert(m.page==Page::Wait && last==KuraAction::Scan);
    s.phase=KuraPhase::Scanning;m.changed(s);assert(m.page==Page::Wait);
    s.phase=KuraPhase::Idle;s.networks.count=5;
    std::strcpy(s.networks.ssid[4],"network");m.changed(s); assert(m.page==Page::List);
    touch(270,224); touch(140,64); assert(m.page==Page::Password && std::string(m.ssid)=="network");
    assert(!m.reveal); touch(270,45); assert(m.reveal);
    type("secret"); touch(100,190); type("12");
    touch(240,224);assert(m.page==Page::Wait && last==KuraAction::Join && name=="network" && password=="secret12");
    assert(!m.reveal && remember);
    s.phase=KuraPhase::Failed;m.changed(s);assert(m.page==Page::Error);
    touch(240,224);assert(m.page==Page::Password && std::string(m.pass)=="secret12");
    touch(240,224); s.phase=KuraPhase::Online;m.changed(s);
    assert(m.page==Page::Online && !*m.pass && !m.reveal);
    touch(140,125);assert(m.reveal);
    touch(240,224);assert(m.page==Page::ConfirmStop && !m.reveal);
    touch(40,224);assert(m.page==Page::Online);
    touch(240,224);touch(240,224);assert(last==KuraAction::Stop);
    s.phase=KuraPhase::Idle; m.changed(s);assert(m.page==Page::Menu);
    touch(150,140);assert(m.page==Page::Wait && last==KuraAction::Hotspot);
    m.close();m.enter(s);touch(140,82);m.changed(s);touch(159,224);
    assert(m.page==Page::Ssid);
    type("hidden");touch(240,224);assert(m.page==Page::Password);
    touch(240,224);assert(m.page==Page::Password && *m.hint);
    type("abcd");touch(32,190);type("EFGH");touch(96,190);type("123!");
    touch(269,69);
    touch(270,190);touch(175,190);touch(235,224);
    assert(m.page==Page::Wait && name=="hidden" && password=="abcdEFGH123 " && !remember);
    m.close();
    std::strcpy(s.saved_ssid,"network");
    m.enter(s);touch(149,188);assert(m.page==Page::Saved);
    touch(149,138);assert(m.page==Page::Wait && last==KuraAction::Reconnect && password.empty());
    s.phase=KuraPhase::Online;m.changed(s);assert(m.page==Page::Online);
    s.phase=KuraPhase::Idle;m.changed(s);touch(149,188);
    touch(240,224);assert(m.page==Page::ConfirmForget);
    touch(40,224);assert(m.page==Page::Saved);
    touch(240,224);touch(240,224);assert(m.page==Page::Wait && last==KuraAction::Forget);
    s.saved_ssid[0]=0;
    m.changed(s);assert(m.page==Page::Menu);
    m.close(); m.enter(s);accept=false;touch(100,82);assert(m.page==Page::Error);
}
