/*
 * SPDX-FileCopyrightText: The LineageOS Project
 * SPDX-License-Identifier: Apache-2.0
 */

#define LOG_TAG "MainlineAudio_Main"

#include <cstdlib>
#include <ctime>
#include <string>
#include <vector>

#include <Log.h>
#include <android/binder_manager.h>
#include <android/binder_process.h>
#include <core-impl/ChildInterface.h>
#ifdef MAINLINE_AUDIO_WITH_BLUETOOTH
#include <aidl/android/media/audio/common/AudioChannelLayout.h>
#include <aidl/android/media/audio/common/AudioDeviceDescription.h>
#include <aidl/android/media/audio/common/AudioDeviceType.h>
#include <aidl/android/media/audio/common/AudioFormatType.h>
#include <aidl/android/media/audio/common/AudioIoFlags.h>
#include <aidl/android/media/audio/common/AudioPort.h>
#include <aidl/android/media/audio/common/AudioPortDeviceExt.h>
#include <aidl/android/media/audio/common/AudioPortExt.h>
#include <aidl/android/media/audio/common/AudioPortMixExt.h>
#include <aidl/android/media/audio/common/AudioProfile.h>
#include <aidl/android/media/audio/common/PcmType.h>
#include <core-impl/Configuration.h>
#endif
#include <core-impl/Module.h>

#include "MainlineConfig.h"
#include "ModuleMainline.h"
#include "Properties.h"
#include "alsa/AlsaError.h"
#include "control/ControlService.h"

using aidl::android::hardware::audio::core::ChildInterface;
using aidl::android::hardware::audio::core::Module;
using aidl::android::hardware::audio::core::mainline::MainlineConfig;
using aidl::android::hardware::audio::core::mainline::ModuleMainline;
using aidl::android::hardware::audio::core::mainline::Properties;
using aidl::android::hardware::audio::core::mainline::control::ControlService;
using aidl::android::hardware::audio::core::mainline::control::MixerSettings;
using aidl::android::hardware::audio::core::mainline::control::OutputSettingsStore;
using aidl::android::hardware::audio::core::mainline::control::SettingsStore;

namespace {

constexpr int kBinderThreadPoolSize = 16;

// Registers `module` as android.hardware.audio.core.IModule/<instance>.
bool RegisterModule(const std::shared_ptr<Module>& module, const std::string& instance,
                    std::vector<ChildInterface<Module>>* keep_alive) {
    if (module == nullptr) {
        LOG(ERROR) << "no module instance for " << instance;
        return false;
    }
    ChildInterface<Module> child;
    child = module;
    const std::string fqn = std::string(Module::descriptor) + "/" + instance;
    if (const binder_status_t status = AServiceManager_addService(child.getBinder(), fqn.c_str());
        status != STATUS_OK) {
        LOG(ERROR) << "failed to register " << fqn << ": " << status;
        return false;
    }
    LOG(INFO) << "registered " << fqn;
    keep_alive->push_back(std::move(child));
    return true;
}

// Instantiates one of the example HAL's software modules (r_submix,
// bluetooth). These have no hardware dependency.
void RegisterExampleModule(Module::Type type, const std::string& instance,
                           std::vector<ChildInterface<Module>>* keep_alive) {
    // Passing no configuration at all, rather than an empty one: Module only
    // falls back to the built-in configuration of its type when it is null.
    // The single argument createInstance() hands out an empty one instead,
    // which leaves the module without a single port.
    std::shared_ptr<Module> module = Module::createInstance(type, nullptr);
    if (module == nullptr) {
        LOG(ERROR) << "failed to create the " << instance << " module";
        return;
    }
    RegisterModule(module, instance, keep_alive);
}

#ifdef MAINLINE_AUDIO_WITH_BLUETOOTH
// Augments the example HAL's Bluetooth configuration (A2DP, Hearing Aid, LE
// Audio) with Bluetooth SCO/HFP software-datapath device and mix ports.
// Mainline ALSA has no hardware BT-SCO offload, so HFP voice audio runs over
// HCI in software (bluetooth.hfp.software_datapath.enabled=true) via
// ModuleBluetooth -> DevicePortProxy -> HfpSoftwareAudioProvider.
std::unique_ptr<Module::Configuration> BuildBluetoothConfiguration() {
    auto config = aidl::android::hardware::audio::core::internal::getConfiguration(
            Module::Type::BLUETOOTH);
    if (config == nullptr) return nullptr;

    using aidl::android::hardware::audio::core::AudioRoute;
    using aidl::android::media::audio::common::AudioChannelLayout;
    using aidl::android::media::audio::common::AudioDeviceDescription;
    using aidl::android::media::audio::common::AudioDeviceType;
    using aidl::android::media::audio::common::AudioFormatType;
    using aidl::android::media::audio::common::AudioIoFlags;
    using aidl::android::media::audio::common::AudioPort;
    using aidl::android::media::audio::common::AudioPortDeviceExt;
    using aidl::android::media::audio::common::AudioPortExt;
    using aidl::android::media::audio::common::AudioPortMixExt;
    using aidl::android::media::audio::common::AudioProfile;
    using aidl::android::media::audio::common::PcmType;

    // Matches HfpSoftwareAudioProvider: 16-bit mono at 8 kHz (CVSD),
    // 16 kHz (mSBC WBS), and 32 kHz (LC3-SWB).
    AudioProfile hfpProfile;
    hfpProfile.format.type = AudioFormatType::PCM;
    hfpProfile.format.pcm = PcmType::INT_16_BIT;
    hfpProfile.channelMasks.push_back(AudioChannelLayout::make<AudioChannelLayout::layoutMask>(
            AudioChannelLayout::LAYOUT_MONO));
    hfpProfile.sampleRates = {8000, 16000, 32000};
    const std::vector<AudioProfile> hfpProfiles = {std::move(hfpProfile)};

    auto makeScoDevicePort = [&](const char* name, AudioDeviceType devType, bool isInput) {
        AudioPortDeviceExt deviceExt;
        deviceExt.device.type.type = devType;
        deviceExt.device.type.connection = AudioDeviceDescription::CONNECTION_BT_SCO;

        AudioPort port;
        port.id = config->nextPortId++;
        port.name = name;
        port.flags = isInput ? AudioIoFlags::make<AudioIoFlags::Tag::input>(0)
                             : AudioIoFlags::make<AudioIoFlags::Tag::output>(0);
        port.ext = AudioPortExt::make<AudioPortExt::Tag::device>(std::move(deviceExt));
        config->ports.push_back(port);
        config->connectedProfiles[port.id] = hfpProfiles;
        return port.id;
    };

    auto makeMixPort = [&](const char* name, bool isInput) {
        AudioPortMixExt mixExt;
        mixExt.maxOpenStreamCount = 1;
        mixExt.maxActiveStreamCount = 1;

        AudioPort port;
        port.id = config->nextPortId++;
        port.name = name;
        port.flags = isInput ? AudioIoFlags::make<AudioIoFlags::Tag::input>(0)
                             : AudioIoFlags::make<AudioIoFlags::Tag::output>(0);
        port.ext = AudioPortExt::make<AudioPortExt::Tag::mix>(std::move(mixExt));
        config->ports.push_back(port);
        return port.id;
    };

    auto addRoute = [&](int32_t sourcePortId, int32_t sinkPortId) {
        AudioRoute route;
        route.sourcePortIds = {sourcePortId};
        route.sinkPortId = sinkPortId;
        config->routes.push_back(std::move(route));
    };

    const int32_t btScoOut = makeScoDevicePort("BT SCO Out", AudioDeviceType::OUT_DEVICE, false);
    const int32_t btScoHeadset =
            makeScoDevicePort("BT SCO Headset", AudioDeviceType::OUT_HEADSET, false);
    const int32_t btScoCarkit =
            makeScoDevicePort("BT SCO Car Kit", AudioDeviceType::OUT_CARKIT, false);
    const int32_t btScoInHeadset =
            makeScoDevicePort("BT SCO Headset Mic", AudioDeviceType::IN_HEADSET, true);

    const int32_t hfpOutMix = makeMixPort("hfp output", false);
    const int32_t hfpInMix = makeMixPort("hfp input", true);

    addRoute(hfpOutMix, btScoOut);
    addRoute(hfpOutMix, btScoHeadset);
    addRoute(hfpOutMix, btScoCarkit);
    addRoute(btScoInHeadset, hfpInMix);

    return config;
}
#endif

}  // namespace

int main() {
    // The example HAL's stream implementation uses std::rand() for the
    // internal command cookie.
    std::srand(static_cast<unsigned int>(std::time(nullptr)));

    // Settings stored through IControl override the properties; this also
    // decides whether new ones run on trial.
    auto settings = std::make_shared<SettingsStore>();
    const Properties properties = Properties::Load(settings->active());
    ::android::base::SetMinimumLogSeverity(properties.verbose_logging ? ::android::base::VERBOSE
                                                                      : ::android::base::DEBUG);
    LOG(INFO) << "Mainline audio HAL starting";
    LOG(INFO) << "properties: " << properties.ToString();

    ABinderProcess_setThreadPoolMaxThreadCount(kBinderThreadPoolSize);
    ABinderProcess_startThreadPool();

    aidl::android::hardware::audio::core::mainline::alsa::InstallAlsaErrorHandler();

    // IConfig/default
    auto config = ndk::SharedRefBase::make<MainlineConfig>();
    const std::string config_fqn = std::string(MainlineConfig::descriptor) + "/default";
    if (const binder_status_t status =
                AServiceManager_addService(config->asBinder().get(), config_fqn.c_str());
        status != STATUS_OK) {
        LOG(ERROR) << "failed to register " << config_fqn << ": " << status;
    } else {
        LOG(INFO) << "registered " << config_fqn;
    }

    // IModule/default: the alsa-lib backed module. Discovery happens here, so
    // the sound cards must already exist when the HAL starts.
    std::vector<ChildInterface<Module>> modules;
    const std::shared_ptr<ModuleMainline> module = ModuleMainline::Create(properties);
    // Mixer values the user set in the settings app: once now, after the UCM
    // boot sequences ran, and again whenever UCM enables a device.
    auto mixer = std::make_shared<MixerSettings>(module->inventory().cards());
    mixer->ApplyAll();
    module->SetDeviceEnabledListener([mixer](int card) { mixer->Apply(card); });
    // Output processing stored through IControl, in force before any stream opens.
    auto outputs = std::make_shared<OutputSettingsStore>(module->output_configs());
    RegisterModule(module, "default", &modules);

    // vendor.mainline.audio.IControl/default: the settings app's view of the
    // module. The HAL works without it, so a failure is only logged.
    auto control = ndk::SharedRefBase::make<ControlService>(module, mixer, settings, outputs);
    const std::string control_fqn = std::string(ControlService::descriptor) + "/default";
    if (const binder_status_t status =
                AServiceManager_addService(control->asBinder().get(), control_fqn.c_str());
        status != STATUS_OK) {
        LOG(ERROR) << "failed to register " << control_fqn << ": " << status;
    } else {
        LOG(INFO) << "registered " << control_fqn;
    }

    // Software modules reused from the example HAL.
    RegisterExampleModule(Module::Type::R_SUBMIX, "r_submix", &modules);
#ifdef MAINLINE_AUDIO_WITH_BLUETOOTH
    if (auto btConfig = BuildBluetoothConfiguration(); btConfig != nullptr) {
        RegisterModule(Module::createInstance(Module::Type::BLUETOOTH, std::move(btConfig)),
                       "bluetooth", &modules);
    } else {
        RegisterExampleModule(Module::Type::BLUETOOTH, "bluetooth", &modules);
    }
#endif

    LOG(INFO) << "Mainline audio HAL ready with " << modules.size() << " module(s)";
    ABinderProcess_joinThreadPool();
    return EXIT_FAILURE;  // Not reached.
}
