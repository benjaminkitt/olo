# build-chromium checks the SDK and stages the finished component.
# The Linux minimal distribution includes only the Linux wrapper sources.
ifndef WORK
$(error Run tools/browser/build-chromium OUTPUT)
endif
makefile := $(abspath $(lastword $(MAKEFILE_LIST)))
src := $(dir $(makefile))
sdk := $(WORK)/cef
obj := $(WORK)/obj
wrapper := $(obj)/libcef_dll_wrapper.a
cef_src := $(sdk)/libcef_dll
cef_cc := $(wildcard $(cef_src)/*.cc $(cef_src)/*/*.cc $(cef_src)/*/*/*.cc)
cef_obj := $(patsubst $(cef_src)/%.cc,$(obj)/cef/%.o,$(cef_cc))
adapter := $(patsubst $(src)%.cpp,$(obj)/%.o,$(filter-out $(src)Subprocess.cpp,$(wildcard $(src)*.cpp)))
helper := $(obj)/Subprocess.o
system := libdrm gbm egl glesv2 fontconfig

flags := -std=c++20 -fPIC -fexceptions -pthread -O2 -DNDEBUG -DCEF_USE_SANDBOX \
         -D_FILE_OFFSET_BITS=64 -D__STDC_CONSTANT_MACROS -D__STDC_FORMAT_MACROS \
         -fvisibility=hidden -fvisibility-inlines-hidden -fno-strict-aliasing \
         -fstack-protector-strong -D_FORTIFY_SOURCE=2 -ffunction-sections -fdata-sections \
         -ffile-prefix-map=$(sdk)=cef -ffile-prefix-map=$(src)= -I$(sdk) -MMD -MP
link := -pthread -Wl,-z,defs,-z,now,-z,relro,-z,noexecstack,--gc-sections \
        -Wl,--disable-new-dtags,-rpath,'$$ORIGIN'

.DELETE_ON_ERROR:
.PHONY: all wrapper
all: $(obj)/libolo-chromium.so $(obj)/olo-cef
wrapper: $(wrapper)

$(obj)/cef/%.o: $(cef_src)/%.cc $(makefile)
	@mkdir -p $(@D)
	$(CXX) $(flags) -DWRAPPING_CEF_SHARED -Wno-attributes -c $< -o $@

$(wrapper): $(cef_obj)
	$(AR) rcsD $@ $^

$(obj)/%.o: $(src)%.cpp $(makefile)
	@mkdir -p $(@D)
	$(CXX) $(flags) $(shell pkg-config --cflags $(system)) -I$(WORK) -I$(src)../adapter -c $< -o $@

$(obj)/libolo-chromium.so: $(adapter) $(wrapper) $(sdk)/Release/libcef.so
	$(CXX) -shared $(link) -Wl,-soname,libolo-chromium.so -o $@ $^ -ldl $(shell pkg-config --libs $(system))

$(obj)/olo-cef: $(helper) $(wrapper) $(sdk)/Release/libcef.so
	$(CXX) -pie $(link) -o $@ $^ -ldl

-include $(cef_obj:.o=.d) $(adapter:.o=.d) $(helper:.o=.d)
