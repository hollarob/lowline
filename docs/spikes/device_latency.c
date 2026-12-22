#include <CoreAudio/CoreAudio.h>
#include <stdio.h>
#include <string.h>
static UInt32 u(AudioObjectID o,UInt32 sel,UInt32 sc){AudioObjectPropertyAddress a={sel,sc,0};UInt32 v=0,s=4;AudioObjectGetPropertyData(o,&a,0,0,&s,&v);return v;}
int main(void){AudioObjectPropertyAddress a={kAudioHardwarePropertyDevices,kAudioObjectPropertyScopeGlobal,0};UInt32 s=0;AudioObjectGetPropertyDataSize(1,&a,0,0,&s);AudioObjectID d[64];s=s>sizeof d?sizeof d:s;AudioObjectGetPropertyData(1,&a,0,0,&s,d);
for(unsigned i=0;i<s/4;i++){CFStringRef n;UInt32 z=sizeof n;AudioObjectPropertyAddress b={kAudioObjectPropertyName,kAudioObjectPropertyScopeGlobal,0};AudioObjectGetPropertyData(d[i],&b,0,0,&z,&n);char c[128]="";CFStringGetCString(n,c,128,kCFStringEncodingUTF8);if(!strstr(c,"Scarlett 18i8"))continue;
Float64 sr=0;z=8;b.mSelector=kAudioDevicePropertyNominalSampleRate;AudioObjectGetPropertyData(d[i],&b,0,0,&z,&sr);AudioValueRange r;z=sizeof r;b.mSelector=kAudioDevicePropertyBufferFrameSizeRange;AudioObjectGetPropertyData(d[i],&b,0,0,&z,&r);
UInt32 in=kAudioObjectPropertyScopeInput,out=kAudioObjectPropertyScopeOutput,sum=0;printf("%s %.0f Hz, buffer range %.0f-%.0f\n",c,sr,r.mMinimum,r.mMaximum);
for(int k=0;k<2;k++){UInt32 sc=k?out:in;AudioObjectID st[16];z=sizeof st;AudioObjectPropertyAddress q={kAudioDevicePropertyStreams,sc,0};AudioObjectGetPropertyData(d[i],&q,0,0,&z,st);UInt32 l=u(d[i],kAudioDevicePropertyLatency,sc),so=u(d[i],kAudioDevicePropertySafetyOffset,sc),sl=u(st[0],kAudioStreamPropertyLatency,kAudioObjectPropertyScopeGlobal);printf("%s: device %u, safety %u, stream %u (streams %u)\n",k?"output":"input",l,so,sl,z/4);sum+=l+so+sl;}
for(int f=16;f<=512;f*=2)if(f>=r.mMinimum)printf("buffer %3d: in-to-out %.1f ms\n",f,(sum+2.0*f)/sr*1000);}
}
