//! Returns a used drawing context to the state of a new one.
//!
//! The graphics library's contexts are of the compatibility kind, which can save most of their
//! settings themselves (`glPushAttrib`). `mark_new` saves them while the context is new and
//! `reset` brings them back; everything that this does not cover is set by hand.

use std::ffi::{c_void, CStr};
use std::ptr::null;
use std::sync::OnceLock;
use windows_sys::Win32::Graphics::OpenGL::{
    glDisable, glEnable, glFlush, glGetError, glGetIntegerv, glLoadIdentity, glMatrixMode,
    glPopAttrib, glPopClientAttrib, glPopMatrix, glPushAttrib, glPushClientAttrib, wglGetProcAddress, GL_ALL_ATTRIB_BITS, GL_NO_ERROR,
};

const CLIENT_ALL_ATTRIB_BITS: u32 = 0xFFFF_FFFF;
const ATTRIB_STACK_DEPTH: u32 = 0x0BB0;
const CLIENT_ATTRIB_STACK_DEPTH: u32 = 0x0BB1;
const MAX_VERTEX_ATTRIBS: u32 = 0x8869;
const MAX_COMBINED_TEXTURE_IMAGE_UNITS: u32 = 0x8B4D;
const MAX_IMAGE_UNITS: u32 = 0x8F38;
const TEXTURE0: u32 = 0x84C0;
const FRAMEBUFFER: u32 = 0x8D40;
const RENDERBUFFER: u32 = 0x8D41;
const TRANSFORM_FEEDBACK: u32 = 0x8E22;
const TRANSFORM_FEEDBACK_ACTIVE: u32 = 0x8E24;
const MAX_TEXTURE_COORDS: u32 = 0x8871;
const TEXTURE_MATRIX_DEPTH: u32 = 0x0BA5;
/// The matrices for models and projection, with the names of their stack depths.
const MATRICES: [(u32, u32); 2] = [(0x1700, 0x0BA3), (0x1701, 0x0BA4)];
const TEXTURE_MATRIX: u32 = 0x1702;
const CURRENT_QUERY: u32 = 0x8865;
const PATCH_VERTICES: u32 = 0x8E72;
const DEFAULT_PATCH_VERTICES: i32 = 3;
const LAST_VERTEX_CONVENTION: u32 = 0x8E4E;
const LOWER_LEFT: u32 = 0x8CA1;
const NEGATIVE_ONE_TO_ONE: u32 = 0x935E;

/// Array, element array, pixel pack and unpack, copy read and write, texture, query,
/// draw and dispatch indirect, uniform, transform feedback, atomic counter, shader storage.
const BUFFER_TARGETS: [u32; 14] = [
    0x8892, 0x8893, 0x88EB, 0x88EC, 0x8F36, 0x8F37, 0x8C2A, 0x9192, 0x8F3F, 0x90EE, 0x8A11, 0x8C8E,
    0x92C0, 0x90D2,
];
/// Buffer targets with numbered slots, and the name of their slot count.
const NUMBERED_BUFFERS: [(u32, u32); 4] =
    [(0x8A11, 0x8A2F), (0x8C8E, 0x8E70), (0x92C0, 0x92DC), (0x90D2, 0x90DD)];
/// Samples passed, any samples passed (exact and rough), primitives generated and written, time.
const QUERY_TARGETS: [u32; 6] = [0x8914, 0x8C2F, 0x8D6A, 0x8C87, 0x8C88, 0x88BF];
/// Switches newer than `glPushAttrib`: sRGB drawing, seamless cube maps, primitive restart (own
/// index and fixed), discarding, depth clamp, point size from programs, sample masks, sample
/// shading, debug output (plain and in order).
const OFF_WHEN_NEW: [u32; 11] = [
    0x8DB9, 0x884F, 0x8F9D, 0x8D69, 0x8C89, 0x864F, 0x8642, 0x8E51, 0x8C36, 0x92E0, 0x8242,
];
const MULTISAMPLE: u32 = 0x809D;

/// Objects that belong to one context have names from 1 upwards; higher ones than this would stay.
/// Of vertex arrays, the only kind that apps make in numbers, that is checked.
const OWN_OBJECT_NAMES: u32 = 4096;
/// Contexts take the names of their framebuffers from a common list, so these go higher.
const FRAMEBUFFER_NAMES: u32 = 16384;

macro_rules! gl_functions {
    ($($field:ident = $name:literal ($($arg:ty),*) $(-> $result:ty)?;)*) => {
        struct Functions { $($field: unsafe extern "system" fn($($arg),*) $(-> $result)?,)* }

        impl Functions {
            /// Needs a current context.
            fn load() -> Option<Self> {
                // SAFETY: each signature is the one in the OpenGL specification.
                Some(Self { $($field: unsafe {
                    std::mem::transmute::<
                        unsafe extern "system" fn() -> isize,
                        unsafe extern "system" fn($($arg),*) $(-> $result)?,
                    >(find($name)?)
                },)* })
            }
        }
    };
}

gl_functions! {
    active_texture = c"glActiveTexture" (u32);
    bind_buffer = c"glBindBuffer" (u32, u32);
    bind_buffers_base = c"glBindBuffersBase" (u32, u32, i32, *const u32);
    bind_framebuffer = c"glBindFramebuffer" (u32, u32);
    bind_image_textures = c"glBindImageTextures" (u32, i32, *const u32);
    bind_program_pipeline = c"glBindProgramPipeline" (u32);
    bind_renderbuffer = c"glBindRenderbuffer" (u32, u32);
    bind_samplers = c"glBindSamplers" (u32, i32, *const u32);
    bind_textures = c"glBindTextures" (u32, i32, *const u32);
    bind_transform_feedback = c"glBindTransformFeedback" (u32, u32);
    bind_vertex_array = c"glBindVertexArray" (u32);
    clip_control = c"glClipControl" (u32, u32);
    debug_message_callback = c"glDebugMessageCallback" (*const c_void, *const c_void);
    delete_framebuffers = c"glDeleteFramebuffers" (i32, *const u32);
    delete_program_pipelines = c"glDeleteProgramPipelines" (i32, *const u32);
    delete_queries = c"glDeleteQueries" (i32, *const u32);
    delete_transform_feedbacks = c"glDeleteTransformFeedbacks" (i32, *const u32);
    delete_vertex_arrays = c"glDeleteVertexArrays" (i32, *const u32);
    end_query = c"glEndQuery" (u32);
    end_transform_feedback = c"glEndTransformFeedback" ();
    get_query = c"glGetQueryiv" (u32, u32, *mut i32);
    is_framebuffer = c"glIsFramebuffer" (u32) -> u8;
    is_transform_feedback = c"glIsTransformFeedback" (u32) -> u8;
    is_vertex_array = c"glIsVertexArray" (u32) -> u8;
    min_sample_shading = c"glMinSampleShading" (f32);
    patch_parameter = c"glPatchParameteri" (u32, i32);
    primitive_restart_index = c"glPrimitiveRestartIndex" (u32);
    provoking_vertex = c"glProvokingVertex" (u32);
    sample_coverage = c"glSampleCoverage" (f32, u8);
    sample_mask = c"glSampleMaski" (u32, u32);
    use_program = c"glUseProgram" (u32);
    disable_vertex_attrib = c"glDisableVertexAttribArray" (u32);
    vertex_attrib = c"glVertexAttrib4f" (u32, f32, f32, f32, f32);
    vertex_attrib_divisor = c"glVertexAttribDivisor" (u32, u32);
}

fn find(name: &CStr) -> Option<unsafe extern "system" fn() -> isize> {
    // SAFETY: the name ends with a zero byte.
    unsafe { wglGetProcAddress(name.as_ptr().cast()) }
}

fn functions() -> Option<&'static Functions> {
    static FUNCTIONS: OnceLock<Option<Functions>> = OnceLock::new();
    FUNCTIONS.get_or_init(Functions::load).as_ref()
}

fn number(name: u32) -> i32 {
    let mut value = 0;
    // SAFETY: only called for names with a single value.
    unsafe { glGetIntegerv(name, &mut value) };
    value
}

/// Saves the settings of the current context, which must be new. Without this it cannot be reset.
pub fn mark_new() -> bool {
    if functions().is_none() {
        return false;
    }
    // SAFETY: plain calls on the current context.
    unsafe {
        glPushAttrib(GL_ALL_ATTRIB_BITS);
        glPushClientAttrib(CLIENT_ALL_ATTRIB_BITS);
    }
    is_marked()
}

fn is_marked() -> bool {
    number(ATTRIB_STACK_DEPTH) == 1 && number(CLIENT_ATTRIB_STACK_DEPTH) == 1
}

/// Makes the current context like new and marks it again. `false` if that did not work.
pub fn reset() -> bool {
    let Some(gl) = functions() else {
        return false;
    };
    if number(ATTRIB_STACK_DEPTH) < 1 || number(CLIENT_ATTRIB_STACK_DEPTH) < 1 {
        return false;
    }
    if !release_objects(gl) {
        return false;
    }
    restore_matrices(gl);
    // SAFETY: plain calls on the current context, whose stacks are not empty.
    unsafe {
        while number(CLIENT_ATTRIB_STACK_DEPTH) > 0 {
            glPopClientAttrib();
        }
        while number(ATTRIB_STACK_DEPTH) > 0 {
            glPopAttrib();
        }
    }
    restore_newer_settings(gl);
    // Restoring the saved settings may have bound something again.
    release_bindings(gl);
    // SAFETY: plain calls on the current context.
    unsafe {
        glFlush();
        // Errors that the last user left behind; one per kind at most.
        for _ in 0..16 {
            if glGetError() == GL_NO_ERROR {
                break;
            }
        }
    }
    mark_new() && unsafe { glGetError() } == GL_NO_ERROR
}

/// `false` if something is still there.
fn release_objects(gl: &Functions) -> bool {
    let names: Vec<u32> = (1..=OWN_OBJECT_NAMES).collect();
    let count = names.len() as i32;
    // Intel's driver would also delete the framebuffers of other apps, which then crash. It does
    // tell whose they are.
    // SAFETY: only asks about names.
    let framebuffers: Vec<u32> =
        (1..=FRAMEBUFFER_NAMES).filter(|&name| unsafe { (gl.is_framebuffer)(name) } != 0).collect();
    // SAFETY: the lists hold as many names as stated and outlive the calls.
    unsafe {
        for target in QUERY_TARGETS {
            let mut running = 0;
            (gl.get_query)(target, CURRENT_QUERY, &mut running);
            if running != 0 {
                (gl.end_query)(target);
            }
        }
        (gl.bind_vertex_array)(0);
        // One that is running can be neither left nor deleted, and there may be paused ones.
        (gl.end_transform_feedback)();
        for &name in names.iter().filter(|&&name| (gl.is_transform_feedback)(name) != 0) {
            (gl.bind_transform_feedback)(TRANSFORM_FEEDBACK, name);
            (gl.end_transform_feedback)();
        }
        (gl.bind_transform_feedback)(TRANSFORM_FEEDBACK, 0);
        (gl.end_transform_feedback)();
        (gl.delete_queries)(count, names.as_ptr());
        (gl.delete_framebuffers)(framebuffers.len() as i32, framebuffers.as_ptr());
        (gl.delete_vertex_arrays)(count, names.as_ptr());
        (gl.delete_transform_feedbacks)(count, names.as_ptr());
        (gl.delete_program_pipelines)(count, names.as_ptr());
        number(TRANSFORM_FEEDBACK_ACTIVE) == 0
            && (gl.is_vertex_array)(OWN_OBJECT_NAMES + 1) == 0
    }
}

/// `glPushAttrib` saves which matrix is selected, but not the matrices.
fn restore_matrices(gl: &Functions) {
    let clear = |matrix, depth| {
        // SAFETY: plain calls on the current context; the last matrix is never removed.
        unsafe {
            glMatrixMode(matrix);
            while number(depth) > 1 {
                glPopMatrix();
            }
            glLoadIdentity();
        }
    };
    for (matrix, depth) in MATRICES {
        clear(matrix, depth);
    }
    for unit in 0..number(MAX_TEXTURE_COORDS) as u32 {
        // SAFETY: the driver has this many units.
        unsafe { (gl.active_texture)(TEXTURE0 + unit) };
        clear(TEXTURE_MATRIX, TEXTURE_MATRIX_DEPTH);
    }
}

fn release_bindings(gl: &Functions) {
    // SAFETY: a null list means "nothing" for each of the slots; the counts come from the driver.
    unsafe {
        (gl.use_program)(0);
        (gl.bind_program_pipeline)(0);
        (gl.bind_framebuffer)(FRAMEBUFFER, 0);
        (gl.bind_renderbuffer)(RENDERBUFFER, 0);
        let units = number(MAX_COMBINED_TEXTURE_IMAGE_UNITS);
        (gl.bind_textures)(0, units, null());
        (gl.bind_samplers)(0, units, null());
        (gl.bind_image_textures)(0, number(MAX_IMAGE_UNITS), null());
        for (target, slots) in NUMBERED_BUFFERS {
            (gl.bind_buffers_base)(target, 0, number(slots), null());
        }
        for target in BUFFER_TARGETS {
            (gl.bind_buffer)(target, 0);
        }
        (gl.active_texture)(TEXTURE0);
    }
}

fn restore_newer_settings(gl: &Functions) {
    // SAFETY: plain calls with the defaults from the OpenGL specification.
    unsafe {
        for switch in OFF_WHEN_NEW {
            glDisable(switch);
        }
        glEnable(MULTISAMPLE);
        (gl.debug_message_callback)(null(), null());
        (gl.clip_control)(LOWER_LEFT, NEGATIVE_ONE_TO_ONE);
        (gl.min_sample_shading)(0.0);
        (gl.patch_parameter)(PATCH_VERTICES, DEFAULT_PATCH_VERTICES);
        (gl.primitive_restart_index)(0);
        (gl.provoking_vertex)(LAST_VERTEX_CONVENTION);
        // Older than the others, but Intel's driver leaves the second value out.
        (gl.sample_coverage)(1.0, 0);
        (gl.sample_mask)(0, u32::MAX);
        for index in 0..number(MAX_VERTEX_ATTRIBS) as u32 {
            (gl.disable_vertex_attrib)(index);
            (gl.vertex_attrib_divisor)(index, 0);
            // The first one is not a setting but draws a vertex in this kind of context.
            if index > 0 {
                (gl.vertex_attrib)(index, 0.0, 0.0, 0.0, 1.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gl_guard::tests::surface;
    use std::collections::BTreeMap;
    use std::ptr::null_mut;
    use windows_sys::Win32::Graphics::OpenGL::*;

    const VERTEX_ATTRIB_VALUES: [u32; 7] = [0x8622, 0x8623, 0x8624, 0x8625, 0x886A, 0x889F, 0x88FE];
    const ALL_NAMES: std::ops::Range<u32> = 0x0B00..0x9600;
    /// The clock, and the number and length of the driver's own log messages.
    const NOT_SETTINGS: [u32; 3] = [0x8E28, 0x9145, 0x8243];

    const MAX_DRAW_BUFFERS: u32 = 0x8824;
    /// Blending, its factors and equations, and the colour mask.
    const DRAW_BUFFER_VALUES: [u32; 8] =
        [0x0BE2, 0x80C8, 0x80C9, 0x80CA, 0x80CB, 0x8009, 0x883D, 0x0C23];

    unsafe fn load<F: Copy>(name: &CStr) -> F {
        let function = find(name).unwrap();
        unsafe { std::mem::transmute_copy(&function) }
    }

    /// Every value the driver tells about the current context.
    fn settings() -> BTreeMap<(u32, u32), Vec<i32>> {
        let gl = functions().unwrap();
        let mut all = BTreeMap::new();
        unsafe {
            let mut read = |group: u32, names: &mut dyn Iterator<Item = u32>| {
                for name in names {
                    let mut values = vec![-77; 1024];
                    glGetIntegerv(name, values.as_mut_ptr());
                    if glGetError() == GL_NO_ERROR {
                        while values.last() == Some(&-77) {
                            values.pop();
                        }
                        all.insert((group, name), values);
                    }
                }
            };
            read(0, &mut ALL_NAMES.filter(|name| !NOT_SETTINGS.contains(name)));
            for unit in 0..number(MAX_COMBINED_TEXTURE_IMAGE_UNITS) as u32 {
                (gl.active_texture)(TEXTURE0 + unit);
                read(1 + unit, &mut [0x8069, 0x806A, 0x8514, 0x8C1D, 0x8919, 0x0BA5, 0x0BA8].into_iter());
            }
            (gl.active_texture)(TEXTURE0);
            let attrib: unsafe extern "system" fn(u32, u32, *mut i32) = load(c"glGetVertexAttribiv");
            for index in 0..number(MAX_VERTEX_ATTRIBS) as u32 {
                for name in VERTEX_ATTRIB_VALUES {
                    let mut values = vec![0; 4];
                    attrib(index, name, values.as_mut_ptr());
                    all.insert((1000 + index, name), values);
                }
            }
            let indexed: unsafe extern "system" fn(u32, u32, *mut i32) = load(c"glGetIntegeri_v");
            for index in 0..number(MAX_DRAW_BUFFERS) as u32 {
                for name in DRAW_BUFFER_VALUES {
                    let mut values = vec![0; 4];
                    indexed(name, index, values.as_mut_ptr());
                    all.insert((2000 + index, name), values);
                }
            }
            while glGetError() != GL_NO_ERROR {}
        }
        all
    }

    /// Changes about everything that an app can change.
    unsafe fn use_like_an_app() {
        type Make = unsafe extern "system" fn(i32, *mut u32);
        type Bind = unsafe extern "system" fn(u32, u32);
        let gl = functions().unwrap();
        unsafe {
            let make = |name: &CStr| {
                let mut object = 0;
                load::<Make>(name)(1, &mut object);
                object
            };
            let buffer = make(c"glGenBuffers");
            (gl.bind_vertex_array)(0);
            for index in 0..number(MAX_VERTEX_ATTRIBS) as u32 {
                (gl.bind_buffer)(0x8892, buffer);
                load::<unsafe extern "system" fn(u32, i32, u32, u8, i32, *const c_void)>(c"glVertexAttribPointer")(
                    index, 2, GL_FLOAT, 1, 24, 8 as _,
                );
                load::<unsafe extern "system" fn(u32)>(c"glEnableVertexAttribArray")(index);
                (gl.vertex_attrib_divisor)(index, 3);
                if index > 0 {
                    (gl.vertex_attrib)(index, 5.0, 6.0, 7.0, 8.0);
                }
            }
            (gl.bind_vertex_array)(make(c"glGenVertexArrays"));
            for target in BUFFER_TARGETS {
                (gl.bind_buffer)(target, buffer);
            }
            for (target, _) in NUMBERED_BUFFERS {
                load::<unsafe extern "system" fn(u32, u32, u32)>(c"glBindBufferBase")(target, 1, buffer);
            }
            let mut texture = 0;
            glGenTextures(1, &mut texture);
            let sampler = make(c"glGenSamplers");
            for unit in 0..number(MAX_COMBINED_TEXTURE_IMAGE_UNITS) as u32 {
                (gl.active_texture)(TEXTURE0 + unit);
                glBindTexture(GL_TEXTURE_2D, texture);
                load::<Bind>(c"glBindSampler")(unit, sampler);
            }
            (gl.bind_framebuffer)(FRAMEBUFFER, make(c"glGenFramebuffers"));
            (gl.bind_renderbuffer)(RENDERBUFFER, make(c"glGenRenderbuffers"));
            load::<Bind>(c"glBeginQuery")(0x8C2F, make(c"glGenQueries"));
            for switch in ALL_NAMES {
                glEnable(switch);
            }
            glDisable(MULTISAMPLE);
            glDisable(GL_DITHER);
            glViewport(1, 2, 3, 4);
            glScissor(5, 6, 7, 8);
            glClearColor(0.1, 0.2, 0.3, 0.4);
            glClearStencil(9);
            glClearDepth(0.25);
            glColorMask(0, 1, 0, 1);
            glDepthMask(0);
            glDepthFunc(GL_GREATER);
            glDepthRange(0.25, 0.75);
            glStencilMask(3);
            glStencilFunc(GL_EQUAL, 1, 7);
            glStencilOp(GL_INCR, GL_DECR, GL_INVERT);
            load::<unsafe extern "system" fn(u32, u32, u32, u32)>(c"glBlendFuncSeparate")(1, 0x0303, 0x0302, 1);
            load::<Bind>(c"glBlendEquationSeparate")(0x800A, 0x800B);
            load::<unsafe extern "system" fn(f32, f32, f32, f32)>(c"glBlendColor")(0.5, 0.6, 0.7, 0.8);
            load::<unsafe extern "system" fn(u32, u32, u32)>(c"glBlendFunci")(1, 0x0302, 0x0303);
            load::<unsafe extern "system" fn(u32, u8, u8, u8, u8)>(c"glColorMaski")(2, 1, 0, 0, 0);
            for (matrix, _) in MATRICES {
                glMatrixMode(matrix);
                glScalef(2.0, 3.0, 4.0);
                glPushMatrix();
                glTranslatef(1.0, 2.0, 3.0);
            }
            (gl.active_texture)(TEXTURE0 + 1);
            glMatrixMode(TEXTURE_MATRIX);
            glScalef(2.0, 3.0, 4.0);
            glPushMatrix();
            glCullFace(GL_FRONT);
            glFrontFace(GL_CW);
            glPolygonOffset(1.0, 2.0);
            glLineWidth(2.0);
            glPixelStorei(GL_UNPACK_ALIGNMENT, 1);
            glPixelStorei(GL_UNPACK_ROW_LENGTH, 100);
            glPixelStorei(GL_PACK_ALIGNMENT, 2);
            glHint(0x8B8B, GL_NICEST);
            (gl.sample_coverage)(0.5, 1);
            (gl.clip_control)(0x8CA2, 0x935F);
            (gl.min_sample_shading)(0.5);
            (gl.patch_parameter)(PATCH_VERTICES, 5);
            (gl.primitive_restart_index)(77);
            (gl.provoking_vertex)(0x8E4D);
            (gl.sample_mask)(0, 1);
        }
    }

    #[test]
    fn a_used_context_becomes_like_a_new_one() {
        let (_surface, dc) = surface();
        unsafe {
            let context = wglCreateContext(dc);
            assert_ne!(wglMakeCurrent(dc, context), 0);
            assert!(mark_new());
            let new = settings();
            for _ in 0..3 {
                use_like_an_app();
                let changed = settings().iter().filter(|(name, value)| new.get(name) != Some(value)).count();
                assert!(changed > 200, "only {changed} settings were changed");
                assert!(reset());
                let left: Vec<String> = settings()
                    .iter()
                    .filter(|(name, value)| new.get(name) != Some(value))
                    .map(|(name, value)| format!("{}/{:x}: {:?} -> {value:?}", name.0, name.1, new.get(name)))
                    .collect();
                assert!(left.is_empty(), "{} of {} left:\n{}", left.len(), new.len(), left.join("\n"));
            }
            wglMakeCurrent(null_mut(), null_mut());
            wglDeleteContext(context);
        }
    }

    /// Starts recording drawn points, as an app may be doing when it is closed.
    unsafe fn record_points(object: u32) {
        type Text = *const *const u8;
        let gl = functions().unwrap();
        unsafe {
            let shader = load::<unsafe extern "system" fn(u32) -> u32>(c"glCreateShader")(0x8B31);
            let source = c"void main() { gl_Position = vec4(0.0); }".as_ptr().cast();
            load::<unsafe extern "system" fn(u32, i32, Text, *const i32)>(c"glShaderSource")(shader, 1, &source, null());
            load::<unsafe extern "system" fn(u32)>(c"glCompileShader")(shader);
            let program = load::<unsafe extern "system" fn() -> u32>(c"glCreateProgram")();
            load::<unsafe extern "system" fn(u32, u32)>(c"glAttachShader")(program, shader);
            let recorded = c"gl_Position".as_ptr().cast();
            load::<unsafe extern "system" fn(u32, i32, Text, u32)>(c"glTransformFeedbackVaryings")(program, 1, &recorded, 0x8C8C);
            load::<unsafe extern "system" fn(u32)>(c"glLinkProgram")(program);
            (gl.use_program)(program);
            let mut buffer = 0;
            load::<unsafe extern "system" fn(i32, *mut u32)>(c"glGenBuffers")(1, &mut buffer);
            (gl.bind_transform_feedback)(TRANSFORM_FEEDBACK, object);
            load::<unsafe extern "system" fn(u32, u32, u32)>(c"glBindBufferBase")(0x8C8E, 0, buffer);
            load::<unsafe extern "system" fn(u32, isize, *const c_void, u32)>(c"glBufferData")(0x8C8E, 4096, null(), 0x88E4);
            load::<unsafe extern "system" fn(u32)>(c"glBeginTransformFeedback")(GL_POINTS);
            assert_eq!(number(TRANSFORM_FEEDBACK_ACTIVE), 1);
        }
    }

    #[test]
    fn a_recording_that_was_left_running_is_ended() {
        let (_surface, dc) = surface();
        unsafe {
            let context = wglCreateContext(dc);
            assert_ne!(wglMakeCurrent(dc, context), 0);
            assert!(mark_new());
            record_points(0);
            assert!(reset());
            let mut object = 0;
            load::<unsafe extern "system" fn(i32, *mut u32)>(c"glGenTransformFeedbacks")(1, &mut object);
            record_points(object);
            load::<unsafe extern "system" fn()>(c"glPauseTransformFeedback")();
            (functions().unwrap().bind_transform_feedback)(TRANSFORM_FEEDBACK, 0);
            assert!(reset());
            assert_eq!((functions().unwrap().is_transform_feedback)(object), 0);
            assert_eq!(number(TRANSFORM_FEEDBACK_ACTIVE), 0);
            wglMakeCurrent(null_mut(), null_mut());
            wglDeleteContext(context);
        }
    }

    #[test]
    fn a_reset_leaves_the_framebuffers_of_other_apps_alone() {
        let (_surface, dc) = surface();
        unsafe {
            let (closed, running) = (wglCreateContext(dc), wglCreateContext(dc));
            assert_ne!(wglShareLists(closed, running), 0);
            assert_ne!(wglMakeCurrent(dc, running), 0);
            let make: unsafe extern "system" fn(i32, *mut u32) = load(c"glGenFramebuffers");
            let gl = functions().unwrap();
            let add = || {
                let mut name = 0;
                make(1, &mut name);
                (gl.bind_framebuffer)(FRAMEBUFFER, name);
                (gl.bind_framebuffer)(FRAMEBUFFER, 0);
                name
            };
            let kept = add();
            assert_ne!(wglMakeCurrent(dc, closed), 0);
            assert!(mark_new());
            let own = add();
            assert!(reset());
            assert_eq!((gl.is_framebuffer)(own), 0);
            assert_ne!(wglMakeCurrent(dc, running), 0);
            assert_ne!((gl.is_framebuffer)(kept), 0, "the running app lost its framebuffer");
            wglMakeCurrent(null_mut(), null_mut());
            wglDeleteContext(running);
            wglDeleteContext(closed);
        }
    }

    #[test]
    fn a_context_that_was_not_marked_is_not_reused() {
        let (_surface, dc) = surface();
        unsafe {
            let context = wglCreateContext(dc);
            assert_ne!(wglMakeCurrent(dc, context), 0);
            assert!(!reset());
            wglMakeCurrent(null_mut(), null_mut());
            wglDeleteContext(context);
        }
    }
}
