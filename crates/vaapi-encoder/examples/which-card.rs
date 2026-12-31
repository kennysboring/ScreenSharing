//! Says which graphics card would encode here, and whether it may on this kernel. It only reads
//! `/sys`: neither the card nor its driver is opened.

use vaapi_encoder::{gpu::Card, kernel};

fn main() {
    match Card::find() {
        Ok(card) => {
            println!("card: {card}");
            match card.check_kernel(kernel::running_release, false) {
                Ok(None) => println!("kernel: any"),
                Ok(Some(_)) => println!("kernel: this one is accepted"),
                Err(why) => println!("refused: {why}"),
            }
        }
        Err(why) => println!("refused: {why}"),
    }
}
