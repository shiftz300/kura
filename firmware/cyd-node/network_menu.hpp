#pragma once
#include "network_ui.hpp"
#include <cstring>

// Pure touch hit-testing and navigation; owns only the in-progress local edit.
class NetworkMenu {
public:
    enum class Page : uint8_t { Closed, Menu, List, Ssid, Password, Wait, Online, Error, ConfirmStop, Saved, ConfirmForget };
    enum class Paint { None, Field, All };
    Page page = Page::Closed;
    KuraAction pending = KuraAction::Scan;
    unsigned start = 0, layout = 0;
    bool reveal = false, remember = true;
    char ssid[33]{}, pass[65]{};
    const char *hint = "";

    void enter(const KuraWifiState &s) {
        clear_edit();
        page = s.phase == KuraPhase::Online ? Page::Online : Page::Menu;
    }
    void close() { clear_edit(); page = Page::Closed; }
    const char *name() const {
        const char *names[] = {"traffic","network","networks","ssid","password","working","connection","network-error","stop","saved","forget"};
        return names[static_cast<unsigned>(page)];
    }
    const char *row(unsigned index) const {
        static const char *const rows[][3] = {
            {"qwertyuiop","asdfghjkl","zxcvbnm.,?"},
            {"QWERTYUIOP","ASDFGHJKL","ZXCVBNM.,?"},
            {"1234567890","!@#$%^&*()","-_=+[]{};:"},
            {"<>?/|\\`~'\"",".,:;+-*/=@","0123456789"}
        };
        return rows[layout][index];
    }
    const char *field() const { return page == Page::Password ? pass : ssid; }
    Paint changed(const KuraWifiState &s) {
        if (page==Page::Closed) return Paint::None;
        if (page==Page::Wait) {
            if (s.phase==KuraPhase::Failed) { page=Page::Error; hint="Network operation failed"; return Paint::All; }
            if (s.phase==KuraPhase::Online && (pending==KuraAction::Join || pending==KuraAction::Hotspot || pending==KuraAction::Reconnect)) {
                clear_edit(); page=Page::Online; return Paint::All;
            }
            if (s.phase==KuraPhase::Idle && pending==KuraAction::Scan) {
                page=Page::List; start=0; return Paint::All;
            }
            if (s.phase==KuraPhase::Idle && (pending==KuraAction::Stop || pending==KuraAction::Forget)) {
                page=Page::Menu; return Paint::All;
            }
        } else if (s.phase==KuraPhase::Online && page!=Page::Online && page!=Page::ConfirmStop) {
            enter(s); return Paint::All;
        } else if (s.phase!=KuraPhase::Online && (page==Page::Online || page==Page::ConfirmStop)) {
            enter(s); return Paint::All;
        }
        return (page==Page::Menu || page==Page::Saved || page==Page::Online) ? Paint::All : Paint::None;
    }
    Paint tap(int x,int y,const KuraWifiState &s) {
        if (x<0 || x>=320 || y<0 || y>=240) return Paint::None;
        switch(page) {
        case Page::Menu:
            if (y>=208) close();
            else if (y>=58 && y<106) return request(KuraAction::Scan);
            else if (y>=116 && y<164) return request(KuraAction::Hotspot);
            else if (y>=170 && y<204 && s.saved_ssid[0]) page=Page::Saved;
            else return Paint::None;
            break;
        case Page::List:
            if (y>=208) {
                if (x<96) page=Page::Menu;
                else if (x<217) { clear_edit(); page=Page::Ssid; }
                else if (s.networks.count>4) start = start ? 0 : 4;
                else return request(KuraAction::Scan);
            } else if (y>=46 && y<190) {
                unsigned index=start+(y-46)/36;
                if (index>=s.networks.count || index>=8) return Paint::None;
                clear_edit(); std::memcpy(ssid,s.networks.ssid[index],32); ssid[32]=0; page=Page::Password;
            } else return Paint::None;
            break;
        case Page::Ssid: case Page::Password:
            if (y>=208) {
                if (x<132) { clear_edit(); page=Page::List; }
                else if (page==Page::Ssid && ssid[0]) { page=Page::Password; layout=0; hint=""; }
                else if (page==Page::Password && std::strlen(pass)>=8) return request(KuraAction::Join);
                else { hint=page==Page::Ssid ? "Enter a network name" : "Use 8-63 chars or 64 hex digits"; return Paint::Field; }
            } else if (page==Page::Password && y>=61 && y<77 && x>=226) {
                remember=!remember; return Paint::Field;
            } else if (page==Page::Password && y>=32 && y<61 && x>=250) {
                reveal=!reveal; return Paint::Field;
            } else if (y>=78 && y<174) {
                unsigned column=x/32;
                const char *keys=row((y-78)/32);
                if (column>=std::strlen(keys)) return Paint::None;
                return append(keys[column]);
            } else if (y>=174 && y<207) {
                if (x<64) layout=layout<2 ? 1-layout : 5-layout;
                else if (x<128) layout=layout<2 ? 2 : 0;
                else if (x<227) return append(' ');
                else {
                    char *buf=page==Page::Password ? pass : ssid;
                    if (*buf) buf[std::strlen(buf)-1]=0;
                    hint=""; return Paint::Field;
                }
            } else return Paint::None;
            break;
        case Page::Online:
            if (y>=208 && x<160) close();
            else if (y>=208) { reveal=false; page=Page::ConfirmStop; }
            else if (y>=83 && y<=198) reveal=!reveal;
            else return Paint::None;
            break;
        case Page::ConfirmStop:
            if (y<208) return Paint::None;
            if (x<160) page=Page::Online;
            else return request(KuraAction::Stop);
            break;
        case Page::Saved:
            if (y>=208 && x<160) page=Page::Menu;
            else if (s.saved_ssid[0] && y>=208) page=Page::ConfirmForget;
            else if (s.saved_ssid[0] && y>=116 && y<164) return request(KuraAction::Reconnect);
            else return Paint::None;
            break;
        case Page::ConfirmForget:
            if (y<208) return Paint::None;
            if (x<160) page=Page::Saved;
            else return request(KuraAction::Forget);
            break;
        case Page::Wait:
            if (y>=208 && x<160) close();
            else return Paint::None;
            break;
        case Page::Error:
            if (y<208) return Paint::None;
            if (x<160) { clear_edit(); page=Page::Menu; }
            else if (pending==KuraAction::Join) { page=Page::Password; hint=""; reveal=false; }
            else return request(pending);
            break;
        case Page::Closed: return Paint::None;
        }
        return Paint::All;
    }
private:
    void clear_edit() {
        std::memset(ssid,0,sizeof(ssid)); std::memset(pass,0,sizeof(pass));
        reveal=false; remember=true; layout=0; hint="";
    }
    Paint append(char c) {
        char *buf=page==Page::Password ? pass : ssid;
        size_t len=std::strlen(buf), max=page==Page::Password ? 64 : 32;
        if (len<max) { buf[len]=c; buf[len+1]=0; hint=""; }
        else hint="Maximum length reached";
        return Paint::Field;
    }
    Paint request(KuraAction a) {
        pending=a; reveal=false;
        if (a==KuraAction::Join && std::strlen(pass)==64 && std::strspn(pass,"0123456789abcdefABCDEF")!=64) {
            hint="64-character key must be hexadecimal"; return Paint::Field;
        }
        if (!kura_ui_submit(a, a==KuraAction::Join ? ssid : nullptr, a==KuraAction::Join ? pass : nullptr,
                            a==KuraAction::Join && remember)) {
            hint="Another operation is busy"; page=Page::Error; return Paint::All;
        }
        page=Page::Wait; hint="";
        return Paint::All;
    }
};
