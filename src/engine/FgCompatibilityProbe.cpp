#include "oviora/engine/FgCompatibilityProbe.h"
#include "oviora/pipeline/EnhanceGraph.h"
#include "oviora/gfx/D3D12DeviceContext.h"
#include "oviora/gfx/CommandSlotRing.h"
#include "oviora/ngx/FgCompatibilitySession.h"
#include "oviora/ngx/NgxCoreCache.h"
#include "oviora/FileIdentity.h"
#include "oviora/RuntimePaths.h"
#include "oviora/Log.h"
#include <algorithm>
#include <cstdlib>
#include <format>
#include <fstream>
#include <map>
#include <mutex>
#include <set>
#include <type_traits>
extern "C" {
#include <libavutil/frame.h>
#include <libavutil/pixfmt.h>
}
namespace oviora::engine {
namespace {
std::wstring executable;
std::mutex cacheMutex;
std::set<std::wstring> passed;
std::map<std::wstring,ULONGLONG> failed; // key -> when; the same setup is not tried again at once
// Setups proven in an earlier run of this very program file: driver, adapter, provider DLL and shape in the key
std::string provenStamp(){
    std::error_code e;const auto size=std::filesystem::file_size(executable,e);
    const auto time=std::filesystem::last_write_time(executable,e).time_since_epoch().count();
    return std::format("program {} {}",size,time);
}
std::filesystem::path provenPath(){return runtime::localDataDirectory()/L"cache"/L"fg-proven.txt";}
std::string narrow(const std::wstring& s){std::string o;for(const wchar_t c:s)o+=c<128?char(c):'?';return o;}
bool provenBefore(const std::string& key){
    std::ifstream in(provenPath());std::string line;
    if(!std::getline(in,line)||line!=provenStamp())return false;
    while(std::getline(in,line))if(line==key)return true;
    return false;
}
// Some setup of this adapter and driver was proven: its NGX start is safe in this process
bool adapterProven(const std::string& prefix){
    std::ifstream in(provenPath());std::string line;
    if(!std::getline(in,line)||line!=provenStamp())return false;
    while(std::getline(in,line))if(line.starts_with(prefix))return true;
    return false;
}
void rememberProven(const std::string& key){
    std::error_code e;std::filesystem::create_directories(provenPath().parent_path(),e);
    std::string line;const bool same=[&]{std::ifstream in(provenPath());return std::getline(in,line)&&line==provenStamp();}();
    std::ofstream out(provenPath(),same?std::ios::app:std::ios::trunc);
    if(!same)out<<provenStamp()<<'\n';
    out<<key<<'\n';
}
constexpr DWORD signature=0x56464732;
struct Shared {
    DWORD magic=signature,bytes=sizeof(Shared);
    uint64_t luid=0;
    uint32_t width=0,height=0,multiplier=0,hdr=0;
    wchar_t runtime[32768]{};
    char hash[65]{};
    volatile LONG stage=0,generated=0;
};
static_assert(std::is_trivially_copyable_v<Shared>);
struct Handle {
    HANDLE value=nullptr;
    ~Handle(){if(value&&value!=INVALID_HANDLE_VALUE)CloseHandle(value);}
};
struct View {
    Shared* value=nullptr;
    ~View(){if(value)UnmapViewOfFile(value);}
};
std::filesystem::path logPath(DWORD pid){return runtime::logsDirectory()/std::format("fg-probe-{}.log",pid);}
[[noreturn]] void failProbe(Shared& shared, const char* operation) {
    // This disposable process owns all probe resources. A failed provider may
    // hold an internal lock, so neither ReleaseFeature nor DLL detach is safe.
    InterlockedExchange(&shared.stage,-1);
    log::error("fg-probe",std::format("{} failed; terminating isolated probe before provider teardown",operation));
    Logger::instance().flush();
    TerminateProcess(GetCurrentProcess(),1);
    std::abort();
}
}
void setFgCompatibilityProbeExecutable(std::wstring path){executable=std::move(path);}
bool checkFgCompatibility(const pipeline::EnhanceGraphDesc& desc,const gfx::D3D12DeviceContext& ctx,const std::atomic<bool>& cancel){
    if(!desc.enableFg||desc.noFeatures||desc.noNgx||desc.frameGenerationBackend!=FrameGenerationBackend::Dlss||
       !ngx::FgCompatibilitySession::requested(ctx.adapter().vendorId,ctx.adapter().deviceId))return true;
    if(executable.empty()){
        log::warn("fg-probe","diagnostic host has no child entry; external test timeout required");return true;
    }
    // One look at the DLL per run while the file stays the same (hash and signature take up to half a second)
    static std::mutex identityMutex;static std::map<std::wstring,std::pair<std::pair<uint64_t,int64_t>,FileIdentity>> identities;
    FileIdentity identity;IdentityError error;
    {
        std::lock_guard lock(identityMutex);
        const auto dll=std::filesystem::path(desc.runtimeAbsPath)/L"nvngx_dlssg.dll";std::error_code e;
        const std::pair<uint64_t,int64_t> mark{std::filesystem::file_size(dll,e),std::filesystem::last_write_time(dll,e).time_since_epoch().count()};
        const auto known=identities.find(dll.wstring());
        if(!e&&known!=identities.end()&&known->second.first==mark)identity=known->second.second;
        else{
            if(!computeFileIdentity(dll.wstring(),identity,error))return false;
            if(!e)identities[dll.wstring()]={mark,identity};
        }
    }
    const auto key=std::format(L"{}:{}:{}:{}:{}:{}:{}:{}",ctx.adapter().luid,ctx.adapter().deviceId,ctx.adapter().driverVersion,
        std::wstring(identity.sha256Upper.begin(),identity.sha256Upper.end()),desc.workWidth,desc.workHeight,desc.fgMultiplier,desc.hdrOutput);
    // The adapter's LUID changes with every start of Windows: the kept key has none
    const auto kept=narrow(std::format(L"{}:{}:{}:{}:{}:{}:{}",ctx.adapter().deviceId,ctx.adapter().driverVersion,
        std::wstring(identity.sha256Upper.begin(),identity.sha256Upper.end()),desc.workWidth,desc.workHeight,desc.fgMultiplier,desc.hdrOutput));
    {
        std::lock_guard lock(cacheMutex);if(passed.contains(key))return !cancel;
        const auto bad=failed.find(key);
        if(bad!=failed.end()&&GetTickCount64()-bad->second<30000){log::warn("fg-probe","this setup failed moments ago; not tried again yet");return false;}
        if(provenBefore(kept)){log::info("fg-probe","setup proven in an earlier run");passed.insert(key);return !cancel;}
    }
    if(cancel||desc.runtimeAbsPath.size()>=32768)return false;
    SECURITY_ATTRIBUTES security{sizeof(security),nullptr,TRUE};
    Handle mapping{CreateFileMappingW(INVALID_HANDLE_VALUE,&security,PAGE_READWRITE,0,sizeof(Shared),nullptr)};
    if(!mapping.value)return false;
    View view{static_cast<Shared*>(MapViewOfFile(mapping.value,FILE_MAP_ALL_ACCESS,0,0,sizeof(Shared)))};
    if(!view.value)return false;
    auto& s=*new(view.value) Shared{};
    s.luid=ctx.adapter().luid;s.width=desc.workWidth;s.height=desc.workHeight;s.multiplier=desc.fgMultiplier;s.hdr=desc.hdrOutput;
    wcscpy_s(s.runtime,desc.runtimeAbsPath.c_str());strcpy_s(s.hash,identity.sha256Upper.c_str());
    Handle job{CreateJobObjectW(nullptr,nullptr)};
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION limits{};limits.BasicLimitInformation.LimitFlags=JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if(!job.value||!SetInformationJobObject(job.value,JobObjectExtendedLimitInformation,&limits,sizeof(limits)))return false;
    SIZE_T bytes=0;InitializeProcThreadAttributeList(nullptr,1,0,&bytes);std::vector<std::byte> attrs(bytes);
    STARTUPINFOEXW startup{};startup.StartupInfo.cb=sizeof(startup);startup.StartupInfo.dwFlags=STARTF_USESHOWWINDOW;startup.StartupInfo.wShowWindow=SW_HIDE;
    startup.lpAttributeList=reinterpret_cast<PPROC_THREAD_ATTRIBUTE_LIST>(attrs.data());
    if(!InitializeProcThreadAttributeList(startup.lpAttributeList,1,0,&bytes))return false;
    const bool inherited=UpdateProcThreadAttribute(startup.lpAttributeList,0,PROC_THREAD_ATTRIBUTE_HANDLE_LIST,&mapping.value,sizeof(HANDLE),nullptr,nullptr)!=FALSE;
    auto command=std::format(L"\"{}\" --fg-compat-probe {}",executable,reinterpret_cast<uintptr_t>(mapping.value));
    PROCESS_INFORMATION info{};
    const bool started=inherited&&CreateProcessW(executable.c_str(),command.data(),nullptr,nullptr,TRUE,
        EXTENDED_STARTUPINFO_PRESENT|CREATE_NO_WINDOW|CREATE_SUSPENDED,nullptr,nullptr,&startup.StartupInfo,&info);
    DeleteProcThreadAttributeList(startup.lpAttributeList);SetHandleInformation(mapping.value,HANDLE_FLAG_INHERIT,0);
    if(!started){log::error("fg-probe",std::format("launch failed win32={}",GetLastError()));return false;}
    Handle process{info.hProcess},thread{info.hThread};
    if(!AssignProcessToJobObject(job.value,process.value)||ResumeThread(thread.value)==DWORD(-1)){
        TerminateProcess(process.value,1);WaitForSingleObject(process.value,5000);return false;
    }
    log::info("fg-probe",std::format("started pid={} multiplier={} extent={}x{} log={}",info.dwProcessId,s.multiplier,s.width,s.height,logPath(info.dwProcessId).string()));
    const auto start=GetTickCount64();DWORD wait=WAIT_TIMEOUT;
    const ULONGLONG timeout=GetEnvironmentVariableW(L"OVIORA_TEST_FG_PROBE_HANG",nullptr,0)?2000:60000;
    while(!cancel&&GetTickCount64()-start<timeout&&(wait=WaitForSingleObject(process.value,100))==WAIT_TIMEOUT){}
    if(wait!=WAIT_OBJECT_0){
        TerminateJobObject(job.value,124);WaitForSingleObject(process.value,5000);
        log::error("fg-probe",std::format("cancelled={} timeoutOrWaitFailure=true stage={} log={}",cancel.load(),InterlockedCompareExchange(&s.stage,0,0),logPath(info.dwProcessId).string()));return false;
    }
    DWORD code=1;GetExitCodeProcess(process.value,&code);
    const LONG stage=InterlockedCompareExchange(&s.stage,0,0),generated=InterlockedCompareExchange(&s.generated,0,0);
    const bool ok=code==0&&stage==4&&generated==LONG(2*(s.multiplier-1));
    log::info("fg-probe",std::format("finished pid={} exit={} stage={} generated={} passed={} log={}",info.dwProcessId,code,stage,generated,ok,logPath(info.dwProcessId).string()));
    {std::lock_guard lock(cacheMutex);if(ok){passed.insert(key);rememberProven(kept);}else failed[key]=GetTickCount64();}
    return ok&&!cancel;
}
FgPreparation::~FgPreparation(){cancel_=true;if(worker_.joinable())worker_.join();}
void FgPreparation::warm(const EnhancementSettings& settings,const gfx::D3D12DeviceContext& ctx,const std::wstring& runtimeDirectory){
    const auto& adapter=ctx.adapter();auto plain=settings;
    if(!done_||worker_.joinable()||!ngx::NgxStart::requested(adapter.vendorId,adapter.deviceId)||!disableFailedBackend(plain,FailedBackend::NgxCore))return;
    if(settings.multiplier>1&&settings.frameGenerationBackend==FrameGenerationBackend::Dlss&&
       !adapterProven(narrow(std::format(L"{}:{}:",adapter.deviceId,adapter.driverVersion))))return; // ready() proves it first
    done_=false;
    worker_=std::thread([this,&ctx,runtimeDirectory]{
        start_=ngx::NgxStart::make(ctx.device(),ctx.adapter().vendorId,ctx.adapter().deviceId,runtimeDirectory);
        done_=true;
    });
}
bool FgPreparation::ready(uint64_t revision,const std::function<pipeline::EnhanceGraphDesc()>& describe,const gfx::D3D12DeviceContext& ctx,ngx::NgxCoreCache& cache){
    if(done_&&start_)cache.adopt(std::move(start_));
    if(revision_==revision)return done_;
    auto desc=describe();
    const auto& adapter=ctx.adapter();
    const bool prove=desc.enableFg&&!desc.noFeatures&&!desc.noNgx&&desc.frameGenerationBackend==FrameGenerationBackend::Dlss&&
        !executable.empty()&&ngx::FgCompatibilitySession::requested(adapter.vendorId,adapter.deviceId);
    // Without a start no graph uses NGX on these adapters: there is nothing to end first
    const bool start=pipeline::EnhanceGraph::mayNeedNgxCore(desc)&&ngx::NgxStart::requested(adapter.vendorId,adapter.deviceId)&&!cache.hasStart();
    if(!prove&&!start)return true;
    if(!done_)return false; // the last one is still at work
    if(worker_.joinable())worker_.join();
    revision_=revision;done_=false;
    worker_=std::thread([this,desc=std::move(desc),&ctx,prove,start]{
        // Its verdict is kept; the graph's own preflight reads it
        const bool proven=!prove||checkFgCompatibility(desc,ctx,cancel_);
        if(proven&&start&&!cancel_)start_=ngx::NgxStart::make(ctx.device(),ctx.adapter().vendorId,ctx.adapter().deviceId,desc.runtimeAbsPath);
        done_=true;
    });
    return false;
}
int runFgCompatibilityProbe(HANDLE inherited){
    Handle mapping{inherited};View view{static_cast<Shared*>(MapViewOfFile(mapping.value,FILE_MAP_ALL_ACCESS,0,0,sizeof(Shared)))};
    if(!view.value)return 1;
    auto& s=*view.value;
    if(s.magic!=signature||s.bytes!=sizeof(Shared)||s.runtime[32767]||s.hash[64]||s.width<64||s.height<64||s.width>8192||s.height>8192||s.multiplier<2||s.multiplier>6)return 1;
    Logger::instance().openFile(logPath(GetCurrentProcessId()).wstring());
    // Keep provider-internal errors in the disposable child's diagnostic log.
    SetEnvironmentVariableW(L"OVIORA_TEST_NGX_VERBOSE", L"1");
    if(GetEnvironmentVariableW(L"OVIORA_TEST_FG_PROBE_HANG",nullptr,0))Sleep(INFINITE);
    if(GetEnvironmentVariableW(L"OVIORA_TEST_FG_PROBE_FAIL",nullptr,0))return 1;
    FileIdentity identity;IdentityError error;
    if(!computeFileIdentity((std::filesystem::path(s.runtime)/L"nvngx_dlssg.dll").wstring(),identity,error)||identity.sha256Upper!=s.hash)return 1;
    CoInitializeEx(nullptr,COINIT_MULTITHREADED);
    bool ok=false;
    {
        gfx::D3D12DeviceContext ctx;gfx::CommandSlotRing ring;pipeline::EnhanceGraph graph(ctx,ring);Status status;
        gfx::DeviceContextDesc device;device.requiredVendorId=0x10de;device.requiredLuid=s.luid;device.commandSlotCount=6;
        InterlockedExchange(&s.stage,1);
        if(ctx.initialize(device,status)&&ctx.adapter().luid==s.luid&&ring.initialize(ctx.device(),ctx.directQueue(),ctx.fence(),ctx.fenceEvent(),6,status)){
            pipeline::EnhanceGraphDesc desc;desc.sourceWidth=desc.workWidth=s.width;desc.sourceHeight=desc.workHeight=s.height;
            desc.enableNr=false;desc.enableSr=false;desc.enableFg=true;desc.fgMultiplier=s.multiplier;desc.runtimeAbsPath=s.runtime;
            desc.hdrInput=desc.hdrOutput=s.hdr!=0;desc.rgbInput=!desc.hdrInput;
            InterlockedExchange(&s.stage,2);
            ok=graph.initialize(desc)&&graph.createViews();
            if(!ok)failProbe(s,"initialization");
            AVFrame* frame=av_frame_alloc();if(!frame)ok=false;
            if(frame){
                frame->format=s.hdr?AV_PIX_FMT_P010LE:AV_PIX_FMT_RGBA;
                frame->width=int(s.width);frame->height=int(s.height);
                frame->color_range=s.hdr?AVCOL_RANGE_MPEG:AVCOL_RANGE_JPEG;
                if(s.hdr){
                    frame->colorspace=AVCOL_SPC_BT2020_NCL;
                    frame->color_primaries=AVCOL_PRI_BT2020;
                    frame->color_trc=AVCOL_TRC_SMPTE2084;
                    frame->chroma_location=AVCHROMA_LOC_LEFT;
                }
                ok=ok&&av_frame_get_buffer(frame,32)>=0;
            }
            if(ok)InterlockedExchange(&s.stage,3);
            for(unsigned i=0;ok&&i<3;++i){
                if(s.hdr){
                    // Match the product's explicit PQ YUV ingress before testing RGB10 FG.
                    for(unsigned y=0;y<s.height;++y){
                        auto* row=reinterpret_cast<uint16_t*>(frame->data[0]+size_t(y)*frame->linesize[0]);
                        for(unsigned x=0;x<s.width;++x)row[x]=uint16_t((128+((x+i*8)/32+y/32)%2*480)<<6);
                    }
                    for(unsigned y=0;y<(s.height+1)/2;++y){
                        auto* row=reinterpret_cast<uint16_t*>(frame->data[1]+size_t(y)*frame->linesize[1]);
                        std::fill_n(row,2*((s.width+1)/2),uint16_t(512<<6));
                    }
                }else{
                    for(unsigned y=0;y<s.height;++y)for(unsigned x=0;x<s.width;++x){auto* p=frame->data[0]+size_t(y)*frame->linesize[0]+x*4;const unsigned value=32+((x+i*8)/32+y/32)%2*180;p[0]=p[1]=p[2]=uint8_t(value);p[3]=255;}
                }
                pipeline::EnhanceGraph::FrameOutputs output;
                ok=graph.process(frame,i*(1000.0/60),i==0,output)&&ring.waitIdle()&&graph.resolveGeneration(output);
                if(!ok)failProbe(s,"Create/Evaluate or GPU completion");
                unsigned valid=0;
                for(unsigned j=0;ok&&j<output.batch.count;++j)if(output.batch.frames[j].kind==pipeline::FrameKind::Generated&&output.batch.frames[j].validity==pipeline::GenerationValidity::Valid)++valid;
                if(i&&valid!=s.multiplier-1)ok=false;
                if(!ok)failProbe(s,"generated output validation");
                InterlockedExchangeAdd(&s.generated,LONG(valid));
            }
            av_frame_free(&frame);ok=ring.drainQueue()&&ok;
        }
        graph.shutdown();ring.shutdown();ctx.shutdown();
    }
    ok=ok&&ngx::FgCompatibilitySession::processHealthy();
    if(ok)InterlockedExchange(&s.stage,4);
    log::info("fg-probe",std::format("Create/Evaluate probe passed={} generated={}; image quality requires separate content validation",ok,InterlockedCompareExchange(&s.generated,0,0)));
    Logger::instance().flush();CoUninitialize();return ok?0:1;
}
}
