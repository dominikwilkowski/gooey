/// what a repository is worked on with
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tool {
	#[default]
	Git,
	Jj,
}
