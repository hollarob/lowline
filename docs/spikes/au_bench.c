#include <AudioToolbox/AudioToolbox.h>
#include <math.h>
#include <mach/mach_time.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
static float in[2][4096]; 
static OSStatus cb(void*r,AudioUnitRenderActionFlags*f,const AudioTimeStamp*t,UInt32 b,UInt32 n,AudioBufferList*o){(void)r;(void)f;(void)t;(void)b;for(int c=0;c<2;c++)memcpy(o->mBuffers[c].mData,in[c],n*4);return 0;}
static int cmp(const void*a,const void*b){double x=*(double*)a,y=*(double*)b;return x<y?-1:x>y;}
#define CK(x) do{OSStatus e=(x);if(e){printf("%s -> %d\n",#x,(int)e);return 1;}}while(0)
int main(int argc,char**argv){freopen("/dev/null","w",stderr);mach_timebase_info_data_t tb;mach_timebase_info(&tb);double ns=(double)tb.numer/tb.denom;
for(int i=0;i<4096;i++)for(int c=0;c<2;c++)in[c][i]=.2f*sinf(i*.05f+c);
AudioComponentDescription d={'aufx','PSTj','SoWp',0,0};AudioComponent k=AudioComponentFindNext(0,&d);if(!k){puts("not found");return 1;}
AudioUnit u;CK(AudioComponentInstanceNew(k,&u));
double sr=48000;AudioStreamBasicDescription f={sr,kAudioFormatLinearPCM,kAudioFormatFlagsNativeFloatPacked|kAudioFormatFlagIsNonInterleaved,4,1,4,2,32,0};
CK(AudioUnitSetProperty(u,kAudioUnitProperty_StreamFormat,kAudioUnitScope_Input,0,&f,sizeof f));CK(AudioUnitSetProperty(u,kAudioUnitProperty_StreamFormat,kAudioUnitScope_Output,0,&f,sizeof f));
AURenderCallbackStruct c={cb,0};CK(AudioUnitSetProperty(u,kAudioUnitProperty_SetRenderCallback,kAudioUnitScope_Input,0,&c,sizeof c));
UInt32 m=512;CK(AudioUnitSetProperty(u,kAudioUnitProperty_MaximumFramesPerSlice,kAudioUnitScope_Global,0,&m,4));CK(AudioUnitInitialize(u));
Float64 l=-1;UInt32 z=8;AudioUnitGetProperty(u,kAudioUnitProperty_Latency,0,0,&l,&z);printf("reported plugin latency %.3f ms (default state)\n",l*1000);
if(argc>1){CFURLRef U=CFURLCreateFromFileSystemRepresentation(0,(const UInt8*)argv[1],strlen(argv[1]),0);CFReadStreamRef R=CFReadStreamCreateWithFile(0,U);CFReadStreamOpen(R);CFPropertyListRef P=CFPropertyListCreateWithStream(0,R,0,0,0,0);OSStatus e=AudioUnitSetProperty(u,kAudioUnitProperty_ClassInfo,0,0,&P,sizeof P);printf("state loaded: %d\n",(int)e);}
CFPropertyListRef st=0;UInt32 sz=sizeof st;AudioUnitGetProperty(u,kAudioUnitProperty_ClassInfo,0,0,&st,&sz);if(st){CFDataRef x=CFPropertyListCreateData(0,st,kCFPropertyListXMLFormat_v1_0,0,0);printf("state %ld bytes\n",x?CFDataGetLength(x):-1);}
/* let its main-thread work finish while audio is already being pulled */
{struct{AudioBufferList b;AudioBuffer x;}o;static float w[2][512];AudioTimeStamp q={0};q.mFlags=kAudioTimeStampSampleTimeValid;float pk=0;for(int i=0;i<80;i++){CFRunLoopRunInMode(kCFRunLoopDefaultMode,.1,0);for(int j=0;j<10;j++){o.b.mNumberBuffers=2;for(int y=0;y<2;y++)o.b.mBuffers[y]=(AudioBuffer){1,2048,w[y]};AudioUnitRenderActionFlags g=0;AudioUnitRender(u,&g,&q,0,512,&o.b);q.mSampleTime+=512;pk=0;for(int y=0;y<512;y++)pk=fmaxf(pk,fabsf(w[0][y]));}if(pk>0&&i>=40){printf("signal after %.1f s, peak %.3f (input .200)\n",i*.1,pk);break;}}if(pk==0)puts("still silent after 8 s");}
AudioUnitGetProperty(u,kAudioUnitProperty_Latency,0,0,&l,&z);z=8;AudioUnitGetProperty(u,kAudioUnitProperty_Latency,0,0,&l,&z);printf("reported latency now %.3f ms\n",l*1000);UInt32 np=0;AudioUnitGetPropertyInfo(u,kAudioUnitProperty_ParameterList,0,0,&np,0);AudioUnitParameterID ids[64];np=np>256?256:np;AudioUnitGetProperty(u,kAudioUnitProperty_ParameterList,0,0,ids,&np);
for(unsigned i=0;i<np/4&&i<20;i++){AudioUnitParameterInfo pi;UInt32 y=sizeof pi;AudioUnitGetProperty(u,kAudioUnitProperty_ParameterInfo,0,ids[i],&pi,&y);char nm[64]="";if(pi.cfNameString)CFStringGetCString(pi.cfNameString,nm,64,kCFStringEncodingUTF8);float pv=0;AudioUnitGetParameter(u,ids[i],0,0,&pv);printf("PARAM %s = %.2f (%.0f..%.0f)\n",nm,pv,pi.minValue,pi.maxValue);}
struct{AudioBufferList b;AudioBuffer x;}o;static float out[2][512];static double T[40000];AudioTimeStamp ts={0};ts.mFlags=kAudioTimeStampSampleTimeValid;
UInt32 sizes[]={8,15,16,32};for(int s=0;s<4;s++){UInt32 n=sizes[s];double sum=0,pk=0;int N=(int)(9*sr/n);if(N>40000)N=40000;
{double per=n/sr*1e9/ns;thread_time_constraint_policy_data_t tp={(uint32_t)per,(uint32_t)(per*.5),(uint32_t)per,1};kern_return_t kr=thread_policy_set(mach_thread_self(),THREAD_TIME_CONSTRAINT_POLICY,(thread_policy_t)&tp,THREAD_TIME_CONSTRAINT_POLICY_COUNT);if(kr)printf("realtime failed %d\n",kr);}
uint64_t next=mach_absolute_time();int late=0;for(int i=-500;i<N;i++){o.b.mNumberBuffers=2;for(int q=0;q<2;q++)o.b.mBuffers[q]=(AudioBuffer){1,n*4,out[q]};AudioUnitRenderActionFlags g=0;next+=(uint64_t)(n/sr*1e9/ns);mach_wait_until(next);uint64_t a=mach_absolute_time();OSStatus e=AudioUnitRender(u,&g,&ts,0,n,&o.b);double t=(mach_absolute_time()-a)*ns/1000;if(e){printf("render %d\n",(int)e);return 1;}ts.mSampleTime+=n;if(i>=0){T[i]=t;sum+=t;if((mach_absolute_time()-next)*ns/1e9>n/sr)late++;}for(UInt32 q=0;q<n;q++)pk=fmax(pk,fabs(out[0][q]));}
qsort(T,N,8,cmp);double b=n/sr*1e6;printf("%3u samples = %5.0f us: avg %5.1f us (%.1f%% of a core), 99.9%% %5.1f us, max %6.1f us, output peak %.2f, missed deadline %d of %d\n",n,b,sum/N,sum/N/b*100,T[(int)(N*.999)],T[N-1],pk,late,N);}
AudioComponentInstanceDispose(u);return 0;}
