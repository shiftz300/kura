#pragma once
#include "network_menu.hpp"
#include <cstdio>
#include <cstdlib>
#include <algorithm>

// Fixed logical pixels on the 320x240 panel. All labels are local to the node.
template <class Canvas>
class NetworkView {
    Canvas &p;
    struct KeyFlash {
        int x=0, y=0, w=0, h=0, shade=-1;
        uint32_t start=0;
    } flash;
    uint32_t wait_started=0;
    int previous_bar=-1;
    bool wait_started_valid=false;
    static constexpr uint16_t bg=0x0000, bar=0x18c3, gray=0xad76, white=0xffff, accent=0x6e12;
    void text(const char *s,int x,int y,int f=2,uint16_t ink=white,uint16_t paper=bg) {
        p.setTextColor(ink,paper); p.drawString(s,x,y+2,f);
    }
    void button(int x,int y,int w,int h,const char *s,uint16_t ink=white) {
        if (y==208) { y=216; h=24; }
        p.fillRect(x,y,w,h,bar);
        p.setTextColor(ink,bar);
        p.drawCentreString(s,x+w/2,y+(h-p.fontHeight(2))/2+1,2);
    }
    void nav(const char *left,const char *right) {
        button(0,208,158,32,left); button(160,208,160,32,right);
    }
    static void clean(const char *s,char *out,size_t size) {
        size_t n=0;
        while (n+1<size && *s) {
            unsigned char c=*s++;
            if ((c & 0xc0) != 0x80) out[n++]=c>=32 && c<=126 ? c : '?';
        }
        out[n]=0;
    }
public:
    explicit NetworkView(Canvas &panel):p(panel){}
    void field(const NetworkMenu &m) {
        const bool password=m.page==NetworkMenu::Page::Password;
        const char *value=m.field(); size_t n=std::strlen(value);
        char shown[26];
        if (password && !m.reveal) {
            size_t count=std::min(n,sizeof(shown)-1);
            std::memset(shown,'*',count);shown[count]=0;
        } else clean(value+(n>23 ? n-23 : 0),shown,sizeof(shown));
        p.fillRect(8,32,304,45,bg);
        text(shown[0]?shown:(password?"Enter password":"Enter SSID"),12,37,2,shown[0]?white:gray);
        if(password) button(251,32,62,29,m.reveal?"Hide":"Show");
        if (m.hint[0]) text(m.hint,12,64,1,accent);
        else {
            char info[50];std::snprintf(info,sizeof(info),"%u / %u",(unsigned)n,password?64:32);
            text(info,12,64,1,gray);
        }
        if(password) {
            p.fillRect(226,61,87,15,bar);
            text(m.remember?"Remember: on":"Remember: off",229,64,1,m.remember?accent:gray,bar);
        }
    }
    void pressed_key(int x,int y,uint32_t ms) {
        // Only outline an existing key. Restore its original border on rapid taps.
        if (flash.w) p.drawRect(flash.x,flash.y,flash.w,flash.h,bar);
        flash={};
        if (y>=78 && y<174) {
            flash.x=1+32*(x/32);flash.y=78+32*((y-78)/32);flash.w=30;flash.h=30;
        } else if (y>=174 && y<207) {
            flash.y=175;flash.h=30;
            if (x<64) {flash.x=1;flash.w=61;}
            else if (x<128) {flash.x=65;flash.w=61;}
            else if (x<227) {flash.x=129;flash.w=96;}
            else {flash.x=229;flash.w=90;}
        }
        flash.start=ms;
    }
    void animate(NetworkMenu::Page page,uint32_t ms) {
        if (flash.w && (page==NetworkMenu::Page::Ssid || page==NetworkMenu::Page::Password)) {
            const uint32_t age=ms-flash.start;
            // Monochrome fade returns exactly to the original key background.
            const unsigned level=age<180 ? 3+24*(180-age)*(180-age)/(180*180) : 3;
            if (flash.shade!=int(level)) {
                const uint16_t ink=age>=180 ? bar : uint16_t((level<<11)|(2*level<<5)|level);
                p.drawRect(flash.x,flash.y,flash.w,flash.h,ink);
                flash.shade=level;
            }
            if (age>=180) {p.drawRect(flash.x,flash.y,flash.w,flash.h,bar);flash.w=0;}
        }
        if (page!=NetworkMenu::Page::Wait) return;
        if (!wait_started_valid) {wait_started=ms;wait_started_valid=true;}
        // Smoothstep in each direction. Positions and velocity meet at both ends.
        const unsigned phase=(ms-wait_started)%3600;
        const unsigned u=phase<=1800 ? phase : 3600-phase;
        const int x=236ull*u*u*(5400-2*u)/(1800ull*1800*1800);
        if (x==previous_bar) return;
        if (previous_bar<0) {
            p.fillRect(13,123,290,3,bar);
            p.fillRect(13+x,123,54,3,accent);
        } else {
            // Paint just the old and new exposed ends without clearing the moving bar.
            const int n=std::min(54,std::abs(x-previous_bar));
            const int old_end=x>previous_bar ? previous_bar : previous_bar+54-n;
            const int new_end=x>previous_bar ? x+54-n : x;
            p.fillRect(13+old_end,123,n,3,bar);
            p.fillRect(13+new_end,123,n,3,accent);
        }
        previous_bar=x;
    }
    void render(const NetworkMenu &m,const KuraWifiState &s) {
        using Page=NetworkMenu::Page;
        flash={};
        previous_bar=-1; wait_started_valid=false;
        if(m.page==Page::Closed) return;
        const char *titles[]={"","NETWORK","SELECT NETWORK","NETWORK NAME","PASSWORD","NETWORK","CONNECTION","NETWORK","STOP SERVICE","SAVED WI-FI","FORGET WI-FI"};
        p.fillScreen(bg); p.fillRect(0,0,320,28,bar);
        text("KURA",12,5,2,white,bar);text(titles[unsigned(m.page)],72,9,1,gray,bar);
        char tmp[68];
        switch(m.page){
        case Page::Menu:
            button(12,58,296,48,"Join Wi-Fi");button(12,116,296,48,"Start hotspot");
            if(s.saved_ssid[0]) button(12,170,296,34,"Saved Wi-Fi");
            button(0,208,320,32,"Back");break;
        case Page::List: {
            const unsigned count=std::min<unsigned>(s.networks.count,8);
            if(!count)text("No networks found",12,76);
            for(unsigned i=m.start;i<count && i<m.start+4;++i){
                clean(s.networks.ssid[i],tmp,33);
                if (strchr(tmp,'?')) {
                    char indexed[40];
                    std::snprintf(indexed,sizeof(indexed),"%u. %.32s",i+1,tmp);
                    button(12,46+36*(i-m.start),296,32,indexed);
                } else button(12,46+36*(i-m.start),296,32,tmp);
            }
            button(0,208,92,32,"Back");button(95,208,117,32,"Enter SSID");
            button(215,208,105,32,count>4?(m.start?"Previous":"More"):"Rescan");break;}
        case Page::Ssid: case Page::Password: {
            field(m);
            for(int r=0;r<3;++r){
                auto *keys=m.row(r);
                for(int c=0;keys[c];++c){char key[]={keys[c],0};button(1+32*c,78+32*r,30,30,key);}
            }
            const char *modifier[]={"Shift","abc","More","123"};
            button(1,175,61,30,modifier[m.layout]);button(65,175,61,30,m.layout>=2?"ABC":"123");
            button(129,175,96,30,"Space");button(229,175,90,30,"Delete");
            nav("Back",m.page==Page::Ssid?"Next":"Connect");break;}
        case Page::Wait: {
            const char *verb="Scanning networks...";
            if(m.pending==KuraAction::Join || m.pending==KuraAction::Reconnect)verb="Joining Wi-Fi...";
            else if(m.pending==KuraAction::Hotspot)verb="Starting hotspot...";
            else if(m.pending==KuraAction::Stop)verb="Stopping service...";
            else if(m.pending==KuraAction::Forget)verb="Forgetting Wi-Fi...";
            text(verb,12,83,4);button(0,208,158,32,"Back");break;}
        case Page::Error:
            text("Unable to continue",12,58,4);
            text(m.hint,12,106,2,gray);
            if(s.error) {std::snprintf(tmp,sizeof(tmp),"Error %d",s.error);text(tmp,12,143,1,gray);}
            nav("Back","Retry");break;
        case Page::ConfirmStop:
            text("Stop service?",12,54,4);text("Connected clients will disconnect.",12,102,2,gray);
            nav("Cancel","Stop");break;
        case Page::Saved:
            clean(s.saved_ssid,tmp,33);
            text("SAVED NETWORK",12,47,1,gray);text(tmp,12,65,2);
            button(12,116,296,48,"Reconnect");nav("Back","Forget");break;
        case Page::ConfirmForget:
            text("Forget saved Wi-Fi?",12,54,4);
            text("You will need to enter its password again.",12,102,2,gray);
            nav("Cancel","Forget");break;
        case Page::Online: {
            const uint8_t *ip=reinterpret_cast<const uint8_t*>(&s.ip);
            clean(s.ssid,tmp,33);
            text(s.station?"WI-FI":"HOTSPOT",12,36,1,gray);text(tmp,12,46);
            std::snprintf(tmp,sizeof(tmp),"%u.%u.%u.%u:%u",ip[0],ip[1],ip[2],ip[3],s.port);
            text(tmp,12,68,2,accent);
            if(m.reveal) {
                int y=95;
                if(!s.station && s.ap_password[0]) {
                    text("HOTSPOT PASSWORD",12,y,1,gray);
                    text(s.ap_password,12,y+13,1); y+=33;
                }
                if(s.object_key[0]) {
                    text("OBJECT KEY",12,y,1,gray);
                    std::snprintf(tmp,sizeof(tmp),"%.32s",s.object_key);text(tmp,12,y+14,1);
                    text(s.object_key+32,12,y+28,1);
                }
                button(12,174,296,24,"Hide credentials");
            } else if(s.object_key[0] || s.ap_password[0]) button(12,111,296,42,"Show credentials");
            if (!m.reveal && s.save_error) text("Could not save Wi-Fi",12,179,2,gray);
            nav("Back","Stop service");break;}
        case Page::Closed: break;
        }
    }
};
