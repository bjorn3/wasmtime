use std::cell::{RefCell, UnsafeCell};
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::mem::MaybeUninit;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{ptr, slice};

use cranelift_module::ModuleRelocTarget;

use crate::compiled_blob::{CompiledBlob, ModuleRelocKind};

#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub(crate) struct TlsId(usize);

impl TlsId {
    pub(crate) fn new() -> Self {
        static NEXT_TLS_ID: AtomicUsize = AtomicUsize::new(0);
        Self(NEXT_TLS_ID.fetch_add(1, Ordering::Relaxed))
    }

    pub(crate) fn template(compiled_blob: CompiledBlob) -> Self {
        let id = TlsId::new();
        TLS_DEF
            .lock()
            .unwrap()
            .insert(id, TlsDef::Template(compiled_blob));
        id
    }

    pub(crate) fn lookup_native(lookup_symbol: Box<dyn Fn() -> *mut c_void + Send + Sync>) -> Self {
        let id = TlsId::new();
        TLS_DEF
            .lock()
            .unwrap()
            .insert(id, TlsDef::LookupNative(lookup_symbol));
        id
    }

    pub(crate) unsafe fn macho_native(tlv_desc: *const u8) -> Self {
        let id = TlsId::new();
        TLS_DEF.lock().unwrap().insert(
            id,
            TlsDef::MachoNative(unsafe { &*tlv_desc.cast::<MachoTlvDescriptor>() }),
        );
        id
    }

    pub(crate) fn symbol_addr(&self) -> *const u8 {
        // Use the TLS id itself as the address to put in the TLS GOT slot for this symbol
        ptr::without_provenance(self.0)
    }

    pub(crate) fn perform_relocations(
        &self,
        get_address: impl Fn(&ModuleRelocTarget, ModuleRelocKind) -> *const u8,
    ) {
        match &TLS_DEF.lock().unwrap()[self] {
            TlsDef::Template(template) => {
                template.perform_relocations(get_address);
            }
            TlsDef::LookupNative(_) => {}
            TlsDef::MachoNative(_) => {}
        }
    }
}

#[repr(C)]
struct MachoTlvDescriptor {
    thunk: extern "C" fn(&MachoTlvDescriptor) -> *mut c_void,
    key: usize,
    offset: usize,
}

enum TlsDef {
    Template(CompiledBlob),
    LookupNative(Box<dyn Fn() -> *mut c_void + Send + Sync>),
    MachoNative(&'static MachoTlvDescriptor),
}

static TLS_DEF: Mutex<BTreeMap<TlsId, TlsDef>> = Mutex::new(BTreeMap::new());

thread_local! {
    static TLS_PTR: RefCell<BTreeMap<TlsId, *mut c_void>> = RefCell::new(BTreeMap::new());
    static TLS_DATA: RefCell<Vec<UnsafeCell<Box<[MaybeUninit<u8>]>>>> = RefCell::new(Vec::new());
}

pub(crate) unsafe extern "C" fn tls_get_addr(id: &TlsId) -> *mut c_void {
    println!("{:p} {:x?}", id, *id);

    TLS_PTR.with_borrow_mut(|tls_ptr| {
        *tls_ptr.entry(*id).or_insert_with(|| {
            let tls_template = TLS_DEF.lock().unwrap();
            match &tls_template[id] {
                TlsDef::Template(template) => {
                    let template_data = unsafe {
                        slice::from_raw_parts(
                            template.ptr().cast::<MaybeUninit<u8>>(),
                            template.size(),
                        )
                    };
                    let data: UnsafeCell<Box<[MaybeUninit<u8>]>> =
                        UnsafeCell::new(template_data.to_vec().into_boxed_slice());
                    TLS_DATA.with_borrow_mut(|tls_data| {
                        let data = tls_data.push_mut(data);
                        unsafe { *data.get().cast::<*mut [u8]>() }.cast::<c_void>()
                    })
                }
                // FIXME dlsym returns tlv descriptor on macOS. also we can cache the tlv descriptor on macOS
                // FIXME does windows dlsym equivalent work on tls variables?
                TlsDef::LookupNative(symbol_lookup) => symbol_lookup(),
                TlsDef::MachoNative(tlv_desc) => (tlv_desc.thunk)(tlv_desc),
            }
        })
    })
}
