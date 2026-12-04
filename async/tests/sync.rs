// The lock contract, exercised against both the general-purpose (`std`)
// and the spinlock implementations through one macro.

macro_rules! lock_contract_tests {
    ($mutex:ty, $rwlock:ty) => {
        #[test]
        fn mutex_basic() {
            let mutex = <$mutex>::new(42);
            assert_eq!(*mutex.lock(), 42);
            *mutex.lock() = 100;
            assert_eq!(*mutex.lock(), 100);
        }

        #[test]
        fn rwlock_basic() {
            let lock = <$rwlock>::new(42);

            {
                let r1 = lock.read();
                let r2 = lock.read();
                assert_eq!(*r1, 42);
                assert_eq!(*r2, 42);
            }

            {
                *lock.write() = 100;
            }

            assert_eq!(*lock.read(), 100);
        }

        #[test]
        fn mutex_try_lock() {
            let mutex = <$mutex>::new(42);
            let guard = mutex.lock();
            assert!(mutex.try_lock().is_none());
            drop(guard);
            let guard = mutex.try_lock().expect("the lock is free again");
            assert_eq!(*guard, 42);
        }

        #[test]
        fn rwlock_try_locks() {
            let lock = <$rwlock>::new(42);

            let r1 = lock.try_read().expect("a first reader is admitted");
            let r2 = lock.try_read().expect("a second reader is admitted");
            assert!(lock.try_write().is_none());

            drop(r1);
            drop(r2);
            let _w = lock
                .try_write()
                .expect("a writer is admitted once the readers are gone");
            assert!(lock.try_read().is_none());
        }

        #[test]
        fn mutex_into_inner() {
            let mutex = <$mutex>::new(42);
            assert_eq!(mutex.into_inner(), 42);
        }

        #[test]
        fn rwlock_into_inner() {
            let lock = <$rwlock>::new(42);
            assert_eq!(lock.into_inner(), 42);
        }

        #[test]
        fn mutex_get_mut() {
            let mut mutex = <$mutex>::new(42);
            *mutex.get_mut() = 100;
            assert_eq!(*mutex.lock(), 100);
        }

        #[test]
        fn rwlock_get_mut() {
            let mut lock = <$rwlock>::new(42);
            *lock.get_mut() = 100;
            assert_eq!(*lock.read(), 100);
        }
    };
}

#[cfg(feature = "std")]
mod general {
    use hardy_async::sync::{Mutex, RwLock};

    lock_contract_tests!(Mutex<i32>, RwLock<i32>);
}

mod spin {
    use std::{
        sync::{Arc, Barrier},
        thread::spawn,
    };

    use hardy_async::sync::spin::{Mutex, Once, RwLock};

    lock_contract_tests!(Mutex<i32>, RwLock<i32>);

    #[test]
    fn once_basic() {
        let once: Once<i32> = Once::new();
        assert_eq!(once.get(), None);
        assert!(!once.is_completed());

        let val = once.call_once(|| 42);
        assert_eq!(*val, 42);
        assert!(once.is_completed());
        assert_eq!(once.get(), Some(&42));
    }

    #[test]
    fn once_multiple_calls() {
        let once: Once<i32> = Once::new();

        let val1 = once.call_once(|| 42);
        let val2 = once.call_once(|| 100);

        assert_eq!(*val1, 42);
        assert_eq!(*val2, 42);
    }

    #[test]
    fn once_default() {
        let once: Once<i32> = Once::default();
        assert_eq!(once.get(), None);
    }

    #[test]
    fn once_debug() {
        let once: Once<i32> = Once::new();
        assert_eq!(format!("{once:?}"), "Once(<uninitialized>)");

        once.call_once(|| 42);
        assert_eq!(format!("{once:?}"), "Once(42)");
    }

    #[test]
    fn once_wait_returns_immediately_when_initialized() {
        let once: Once<i32> = Once::new();
        once.call_once(|| 42);
        assert_eq!(*once.wait(), 42);
    }

    // Both threads leave the barrier together, so `wait()` races the initialisation.
    #[test]
    fn once_wait_returns_value_initialized_by_another_thread() {
        let once = Arc::new(Once::new());
        let barrier = Arc::new(Barrier::new(2));

        let handle = {
            let once = once.clone();
            let barrier = barrier.clone();
            spawn(move || {
                barrier.wait();
                *once.wait()
            })
        };

        barrier.wait();
        once.call_once(|| 42);
        assert_eq!(handle.join().unwrap(), 42);
    }
}
